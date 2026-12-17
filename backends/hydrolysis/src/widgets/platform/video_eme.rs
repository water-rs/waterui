//! Pure W3C Encrypted Media Extensions (EME) planning and validation for the
//! web `<video>` player (water-rs/waterui#2463).
//!
//! This module owns the target-independent DRM logic so key-system selection,
//! CENC PSSH parsing, HTTP header/URL validation, offline session decoding,
//! and response-size checks are tested natively as well as compiled into the
//! `wasm32` web bridge.

/// W3C EME key-system identifier for Google Widevine.
pub const KEY_SYSTEM_WIDEVINE: &str = "com.widevine.alpha";
/// W3C EME key-system identifier for Apple `FairPlay` Streaming (modern Safari).
pub const KEY_SYSTEM_FAIRPLAY: &str = "com.apple.fps";
/// Legacy EME key-system identifier for Apple `FairPlay` Streaming.
pub const KEY_SYSTEM_FAIRPLAY_LEGACY: &str = "com.apple.fps.1_0";
/// W3C EME key-system identifier for Microsoft `PlayReady` (recommendation).
pub const KEY_SYSTEM_PLAYREADY_RECOMMENDATION: &str = "com.microsoft.playready.recommendation";
/// Legacy EME key-system identifier for Microsoft `PlayReady`.
pub const KEY_SYSTEM_PLAYREADY: &str = "com.microsoft.playready";
/// W3C EME key-system identifier for `ClearKey`.
pub const KEY_SYSTEM_CLEARKEY: &str = "org.w3.clearkey";

/// DASH-IF / ISO BMFF PSSH `SystemID` for Widevine (`edef8ba9-79d6-4ace-a3c8-27dcd51d21ed`).
const SYSTEM_ID_WIDEVINE: [u8; 16] = [
    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21, 0xed,
];
/// DASH-IF / ISO BMFF PSSH `SystemID` for `FairPlay` (`94ce86fb-07ff-4f43-adb8-93d2fa968ca2`).
const SYSTEM_ID_FAIRPLAY: [u8; 16] = [
    0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96, 0x8c, 0xa2,
];
/// DASH-IF / ISO BMFF PSSH `SystemID` for `PlayReady` (`9a04f079-9840-4286-ab92-e65be0885f95`).
const SYSTEM_ID_PLAYREADY: [u8; 16] = [
    0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88, 0x5f, 0x95,
];
/// W3C EME `ClearKey` PSSH `SystemID` (`e2719d58-a985-b3c9-781a-b030af78d30e`).
const SYSTEM_ID_CLEARKEY: [u8; 16] = [
    0xe2, 0x71, 0x9d, 0x58, 0xa9, 0x85, 0xb3, 0xc9, 0x78, 0x1a, 0xb0, 0x30, 0xaf, 0x78, 0xd3, 0x0e,
];
/// W3C Common PSSH Box `SystemID` (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`).
const SYSTEM_ID_COMMON: [u8; 16] = [
    0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb, 0x4b,
];

/// Ordered key-system candidates used when probing a persistent offline license
/// without an incoming `encrypted` event.
pub const OFFLINE_PROBE_KEY_SYSTEMS: &[&str] = &[
    KEY_SYSTEM_WIDEVINE,
    KEY_SYSTEM_FAIRPLAY,
    KEY_SYSTEM_FAIRPLAY_LEGACY,
    KEY_SYSTEM_PLAYREADY_RECOMMENDATION,
    KEY_SYSTEM_PLAYREADY,
    KEY_SYSTEM_CLEARKEY,
];

/// Common progressive / fMP4 / `WebM` video codec capabilities offered to
/// `navigator.requestMediaKeySystemAccess`.
pub const VIDEO_CONTENT_TYPES: &[&str] = &[
    r#"video/mp4; codecs="avc1.42E01E""#,
    r#"video/mp4; codecs="avc1.640028""#,
    r#"video/mp4; codecs="hev1.1.6.L93.B0""#,
    r#"video/webm; codecs="vp09.00.10.08""#,
];

/// Common progressive / fMP4 / `WebM` audio codec capabilities offered to
/// `navigator.requestMediaKeySystemAccess`.
pub const AUDIO_CONTENT_TYPES: &[&str] = &[
    r#"audio/mp4; codecs="mp4a.40.2""#,
    r#"audio/webm; codecs="opus""#,
];

/// Baseline software-crypto robustness level required by Chromium's Widevine
/// CDM to avoid rejecting empty robustness strings.
pub const WIDEVINE_DEFAULT_ROBUSTNESS: &str = "SW_SECURE_CRYPTO";

/// Target-independent projection of `waterui_video::DrmConfiguration` for
/// validation, endpoint routing, and response-size checks.
#[derive(Debug, Clone, Copy)]
pub struct DrmSpec<'a> {
    pub license_url: Option<&'a str>,
    pub provisioning_url: Option<&'a str>,
    pub request_headers: &'a [(String, String)],
    pub max_response_bytes: usize,
    pub offline_key_set: Option<&'a [u8]>,
}

/// Normalized kind of an EME `MediaKeyMessageEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    LicenseRequest,
    LicenseRenewal,
    LicenseRelease,
    IndividualizationRequest,
}

/// Summary of an EME session's current key statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStatusOutcome {
    /// At least one key is usable or pending without fatal errors.
    Ok,
    /// Playback cannot proceed; carries a human-readable diagnostic.
    Fatal(&'static str),
}

/// Validates `spec` before loading a protected source so misconfigured license
/// endpoints, headers, or offline key sets fail fast.
pub fn validate_drm_spec(spec: DrmSpec<'_>) -> Result<(), String> {
    if let Some(key_set) = spec.offline_key_set {
        let _ = decode_offline_session_id(key_set)?;
    } else if spec.license_url.is_none() {
        return Err(String::from(
            "web EME requires `DrmConfiguration::license_url(...)` for streaming license requests \
             (the browser CDM supplies only the opaque challenge, not a license server URL)",
        ));
    }
    if let Some(url) = spec.license_url {
        validate_http_url(url, "license_url")?;
    }
    if let Some(url) = spec.provisioning_url {
        validate_http_url(url, "provisioning_url")?;
    }
    for (name, value) in spec.request_headers {
        validate_http_header(name, value)?;
    }
    Ok(())
}

/// Decodes a persisted EME session id from an offline key-set byte slice.
pub fn decode_offline_session_id(bytes: &[u8]) -> Result<&str, String> {
    if bytes.is_empty() {
        return Err(String::from(
            "offline DRM key-set identity is empty and cannot restore an EME session",
        ));
    }
    std::str::from_utf8(bytes).map_err(|_| {
        String::from(
            "offline DRM key-set identity is not valid UTF-8; web EME persistent sessions are \
             keyed by their UTF-8 `MediaKeySession.sessionId`",
        )
    })
}

/// Resolves the HTTP endpoint for an EME CDM message.
pub fn endpoint_for_message(spec: DrmSpec<'_>, kind: MessageKind) -> Result<&str, String> {
    match kind {
        MessageKind::LicenseRequest | MessageKind::LicenseRenewal | MessageKind::LicenseRelease => {
            spec.license_url.ok_or_else(|| {
                String::from(
                    "DRM session requested a license exchange, but no `license_url` was configured",
                )
            })
        }
        MessageKind::IndividualizationRequest => {
            spec.provisioning_url.or(spec.license_url).ok_or_else(|| {
                String::from(
                    "DRM CDM requested individualization/provisioning, but neither \
                     `provisioning_url` nor `license_url` was configured",
                )
            })
        }
    }
}

/// Returns the default `Content-Type` for a license or provisioning request
/// when the application did not provide one explicitly.
#[must_use]
pub fn default_content_type(
    key_system: &str,
    headers: &[(String, String)],
) -> Option<&'static str> {
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        return None;
    }
    if key_system == KEY_SYSTEM_CLEARKEY {
        Some("application/json")
    } else {
        Some("application/octet-stream")
    }
}

/// Validates an HTTP license or provisioning response size against the
/// configured maximum response size.
pub fn validate_response_size(bytes: usize, max_response_bytes: usize) -> Result<(), String> {
    if bytes > max_response_bytes {
        return Err(format!(
            "DRM server response ({bytes} bytes) exceeds maximum_response_bytes ({max_response_bytes} bytes)"
        ));
    }
    Ok(())
}

/// Returns the EME `initDataTypes` to advertise when probing `key_system` for a
/// persistent offline session prior to any `encrypted` event.
#[must_use]
pub fn offline_init_data_types(key_system: &str) -> &'static [&'static str] {
    match key_system {
        KEY_SYSTEM_FAIRPLAY | KEY_SYSTEM_FAIRPLAY_LEGACY => &["sinf", "skd", "cenc"],
        KEY_SYSTEM_PLAYREADY_RECOMMENDATION | KEY_SYSTEM_PLAYREADY => &["cenc"],
        KEY_SYSTEM_CLEARKEY => &["cenc", "keyids", "webm"],
        _ => &["cenc", "webm"],
    }
}

/// Selects ordered EME key-system candidates from the `encrypted` event's
/// `(init_data_type, init_data)`.
///
/// Fails fast with a clear error when the initialization data type or every
/// PSSH `SystemID` in `cenc` init data is unrecognized on web EME.
pub fn select_key_systems(
    init_data_type: &str,
    init_data: &[u8],
) -> Result<Vec<&'static str>, String> {
    match init_data_type {
        "cenc" => select_cenc_key_systems(init_data),
        "keyids" => Ok(vec![KEY_SYSTEM_CLEARKEY]),
        "webm" => Ok(vec![KEY_SYSTEM_WIDEVINE, KEY_SYSTEM_CLEARKEY]),
        "sinf" | "skd" => Ok(vec![KEY_SYSTEM_FAIRPLAY, KEY_SYSTEM_FAIRPLAY_LEGACY]),
        "" => Err(String::from(
            "encrypted media event carried an empty initialization data type",
        )),
        other => Err(format!(
            "unsupported EME initialization data type `{other}`"
        )),
    }
}

/// Parses ISO BMFF `'pssh'` boxes from `cenc` initialization data and maps
/// their `SystemIDs` to ordered EME key-system identifiers.
fn select_cenc_key_systems(init_data: &[u8]) -> Result<Vec<&'static str>, String> {
    let system_ids = parse_pssh_system_ids(init_data)?;
    if system_ids.is_empty() {
        return Err(String::from(
            "CENC initialization data contained no valid `pssh` boxes",
        ));
    }

    let mut candidates = Vec::new();
    let mut unknown = Vec::new();
    for id in system_ids {
        match id {
            SYSTEM_ID_WIDEVINE => push_unique(&mut candidates, KEY_SYSTEM_WIDEVINE),
            SYSTEM_ID_FAIRPLAY => {
                push_unique(&mut candidates, KEY_SYSTEM_FAIRPLAY);
                push_unique(&mut candidates, KEY_SYSTEM_FAIRPLAY_LEGACY);
            }
            SYSTEM_ID_PLAYREADY => {
                push_unique(&mut candidates, KEY_SYSTEM_PLAYREADY_RECOMMENDATION);
                push_unique(&mut candidates, KEY_SYSTEM_PLAYREADY);
            }
            SYSTEM_ID_CLEARKEY => push_unique(&mut candidates, KEY_SYSTEM_CLEARKEY),
            SYSTEM_ID_COMMON => {
                push_unique(&mut candidates, KEY_SYSTEM_CLEARKEY);
                push_unique(&mut candidates, KEY_SYSTEM_WIDEVINE);
                push_unique(&mut candidates, KEY_SYSTEM_PLAYREADY_RECOMMENDATION);
                push_unique(&mut candidates, KEY_SYSTEM_FAIRPLAY);
            }
            other => unknown.push(format_uuid(other)),
        }
    }

    if candidates.is_empty() {
        return Err(format!(
            "unsupported DRM key system in CENC PSSH (system IDs: {})",
            unknown.join(", ")
        ));
    }
    Ok(candidates)
}

/// Extracts all 16-byte `SystemIDs` from concatenated ISO BMFF `'pssh'` boxes.
pub fn parse_pssh_system_ids(data: &[u8]) -> Result<Vec<[u8; 16]>, String> {
    if data.is_empty() {
        return Err(String::from("CENC initialization data is empty"));
    }
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        if data.len() - offset < 8 {
            return Err(format!(
                "truncated ISO BMFF box header in CENC initData at byte {offset}"
            ));
        }
        let size32 = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let box_type = &data[offset + 4..offset + 8];
        let (header_len, box_size) = if size32 == 0 {
            (8usize, data.len() - offset)
        } else if size32 == 1 {
            if data.len() - offset < 16 {
                return Err(format!(
                    "truncated 64-bit ISO BMFF box size in CENC initData at byte {offset}"
                ));
            }
            let size64 = u64::from_be_bytes([
                data[offset + 8],
                data[offset + 9],
                data[offset + 10],
                data[offset + 11],
                data[offset + 12],
                data[offset + 13],
                data[offset + 14],
                data[offset + 15],
            ]);
            let size = usize::try_from(size64).map_err(|_| {
                format!("ISO BMFF box size {size64} overflows addressable length at byte {offset}")
            })?;
            (16usize, size)
        } else {
            (8usize, size32 as usize)
        };

        if box_size < header_len || offset.saturating_add(box_size) > data.len() {
            return Err(format!(
                "invalid ISO BMFF box size {box_size} at byte {offset} (initData length {})",
                data.len()
            ));
        }

        if box_type == b"pssh" {
            // FullBox: 4 bytes (version + flags) + 16 bytes SystemID + 4 bytes DataSize minimum.
            let sys_start = offset + header_len + 4;
            let sys_end = sys_start + 16;
            if sys_end + 4 > offset + box_size {
                return Err(format!(
                    "truncated `pssh` box in CENC initData at byte {offset}"
                ));
            }
            let mut id = [0u8; 16];
            id.copy_from_slice(&data[sys_start..sys_end]);
            out.push(id);
        }

        offset += box_size;
    }
    Ok(out)
}

/// Evaluates the normalized status names reported by a `MediaKeySession`'s
/// `keyStatuses` map.
#[must_use]
pub fn evaluate_key_statuses<'a>(statuses: impl IntoIterator<Item = &'a str>) -> KeyStatusOutcome {
    let mut saw_any = false;
    let mut saw_usable_or_pending = false;
    let mut saw_expired = false;
    for status in statuses {
        saw_any = true;
        match status {
            "internal-error" => {
                return KeyStatusOutcome::Fatal("CDM reported an internal key error");
            }
            "output-restricted" => {
                return KeyStatusOutcome::Fatal(
                    "DRM playback blocked by output protection restriction (output-restricted)",
                );
            }
            "usable" | "status-pending" | "output-downscaled" => {
                saw_usable_or_pending = true;
            }
            "expired" => {
                saw_expired = true;
            }
            _ => {}
        }
    }
    if saw_any && saw_expired && !saw_usable_or_pending {
        return KeyStatusOutcome::Fatal("DRM license keys have expired");
    }
    KeyStatusOutcome::Ok
}

/// Returns the robustness string to advertise in `MediaKeySystemMediaCapability`
/// for `key_system`.
#[must_use]
pub fn robustness_for_key_system(key_system: &str) -> &'static str {
    if key_system == KEY_SYSTEM_WIDEVINE {
        WIDEVINE_DEFAULT_ROBUSTNESS
    } else {
        ""
    }
}

fn push_unique(list: &mut Vec<&'static str>, value: &'static str) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn format_uuid(bytes: [u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn validate_http_url(url: &str, field: &str) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        Ok(())
    } else {
        Err(format!(
            "DRM `{field}` must use `http://` or `https://`, got `{url}`"
        ))
    }
}

/// Validates an HTTP header name/value pair per RFC 9110 token rules before
/// passing it to Fetch `Headers::append`.
fn validate_http_header(name: &str, value: &str) -> Result<(), String> {
    if name.is_empty() || !name.bytes().all(is_http_token_byte) {
        return Err(format!("invalid DRM request header name `{name}`"));
    }
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(format!(
            "invalid DRM request header value for `{name}` (contains CR, LF, or NUL)"
        ));
    }
    Ok(())
}

const fn is_http_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_'
            | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pssh_box(system_id: [u8; 16], data: &[u8]) -> Vec<u8> {
        let size = u32::try_from(32 + data.len()).expect("test box fits in u32");
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(b"pssh");
        out.extend_from_slice(&0u32.to_be_bytes()); // version 0, flags 0
        out.extend_from_slice(&system_id);
        let data_len = u32::try_from(data.len()).expect("test data fits in u32");
        out.extend_from_slice(&data_len.to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    fn pssh_box_64bit(system_id: [u8; 16], data: &[u8]) -> Vec<u8> {
        let size = (40 + data.len()) as u64;
        let mut out = Vec::with_capacity(40 + data.len());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(b"pssh");
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&system_id);
        let data_len = u32::try_from(data.len()).expect("test data fits in u32");
        out.extend_from_slice(&data_len.to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    fn empty_spec() -> DrmSpec<'static> {
        DrmSpec {
            license_url: None,
            provisioning_url: None,
            request_headers: &[],
            max_response_bytes: 4 * 1024 * 1024,
            offline_key_set: None,
        }
    }

    #[test]
    fn selects_widevine_from_cenc_pssh() {
        let init = pssh_box(SYSTEM_ID_WIDEVINE, b"\x08\x01");
        assert_eq!(
            select_key_systems("cenc", &init).unwrap(),
            vec![KEY_SYSTEM_WIDEVINE]
        );
    }

    #[test]
    fn selects_multiple_key_systems_in_pssh_order_without_duplicates() {
        let mut init = pssh_box(SYSTEM_ID_WIDEVINE, b"wv");
        init.extend(pssh_box(SYSTEM_ID_PLAYREADY, b"pr"));
        init.extend(pssh_box(SYSTEM_ID_WIDEVINE, b"wv2"));
        assert_eq!(
            select_key_systems("cenc", &init).unwrap(),
            vec![
                KEY_SYSTEM_WIDEVINE,
                KEY_SYSTEM_PLAYREADY_RECOMMENDATION,
                KEY_SYSTEM_PLAYREADY,
            ]
        );
    }

    #[test]
    fn parses_64bit_pssh_boxes() {
        let init = pssh_box_64bit(SYSTEM_ID_FAIRPLAY, b"fps");
        assert_eq!(
            select_key_systems("cenc", &init).unwrap(),
            vec![KEY_SYSTEM_FAIRPLAY, KEY_SYSTEM_FAIRPLAY_LEGACY]
        );
    }

    #[test]
    fn common_pssh_offers_standard_key_systems() {
        let init = pssh_box(SYSTEM_ID_COMMON, b"");
        let systems = select_key_systems("cenc", &init).unwrap();
        assert!(systems.contains(&KEY_SYSTEM_CLEARKEY));
        assert!(systems.contains(&KEY_SYSTEM_WIDEVINE));
        assert!(systems.contains(&KEY_SYSTEM_PLAYREADY_RECOMMENDATION));
        assert!(systems.contains(&KEY_SYSTEM_FAIRPLAY));
    }

    #[test]
    fn unknown_pssh_system_id_fails_fast_naming_uuid() {
        let unknown_uuid = [
            0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00,
            0xab, 0xcd,
        ];
        let init = pssh_box(unknown_uuid, b"opaque");
        let err = select_key_systems("cenc", &init).unwrap_err();
        assert!(
            err.contains("aabbccdd-1122-3344-5566-77889900abcd"),
            "error should report exact unknown UUID: {err}"
        );
    }

    #[test]
    fn selects_non_cenc_init_data_types_and_rejects_unknown() {
        assert_eq!(
            select_key_systems("keyids", br#"{"kids":["abc"]}"#).unwrap(),
            vec![KEY_SYSTEM_CLEARKEY]
        );
        assert_eq!(
            select_key_systems("webm", &[1, 2, 3, 4]).unwrap(),
            vec![KEY_SYSTEM_WIDEVINE, KEY_SYSTEM_CLEARKEY]
        );
        assert_eq!(
            select_key_systems("skd", b"skd://asset").unwrap(),
            vec![KEY_SYSTEM_FAIRPLAY, KEY_SYSTEM_FAIRPLAY_LEGACY]
        );
        assert_eq!(
            select_key_systems("sinf", b"sinf-data").unwrap(),
            vec![KEY_SYSTEM_FAIRPLAY, KEY_SYSTEM_FAIRPLAY_LEGACY]
        );
        let err = select_key_systems("proprietary-drm", b"bytes").unwrap_err();
        assert!(err.contains("proprietary-drm"), "{err}");
    }

    #[test]
    fn truncated_or_empty_cenc_init_data_fails_cleanly() {
        assert!(select_key_systems("cenc", &[]).is_err());
        assert!(select_key_systems("cenc", &[0, 0, 0, 8, b'p', b's', b's']).is_err());
        assert!(
            select_key_systems("cenc", &[0, 0, 0, 12, b'p', b's', b's', b'h', 0, 0, 0, 0]).is_err()
        );
    }

    #[test]
    fn validates_drm_spec_and_headers() {
        // Streaming DRM without license_url fails fast.
        assert!(validate_drm_spec(empty_spec()).is_err());

        // Valid streaming DRM passes.
        let good_headers = vec![(
            String::from("Authorization"),
            String::from("Bearer token-123"),
        )];
        let valid = DrmSpec {
            license_url: Some("https://license.example.com/widevine"),
            request_headers: &good_headers,
            ..empty_spec()
        };
        assert!(validate_drm_spec(valid).is_ok());

        // Invalid header name fails fast.
        let bad_name_headers = vec![(String::from("Bad Header"), String::from("value"))];
        let bad_name = DrmSpec {
            license_url: Some("https://license.example.com/widevine"),
            request_headers: &bad_name_headers,
            ..empty_spec()
        };
        assert!(validate_drm_spec(bad_name).is_err());

        // CRLF injection in header value fails fast.
        let bad_val_headers = vec![(String::from("X-Token"), String::from("abc\r\nInjected: 1"))];
        let bad_value = DrmSpec {
            license_url: Some("https://license.example.com/widevine"),
            request_headers: &bad_val_headers,
            ..empty_spec()
        };
        assert!(validate_drm_spec(bad_value).is_err());

        // Non-HTTP license URL fails fast.
        let bad_scheme = DrmSpec {
            license_url: Some("file:///etc/passwd"),
            ..empty_spec()
        };
        assert!(validate_drm_spec(bad_scheme).is_err());
    }

    #[test]
    fn offline_key_set_allows_restoring_without_license_url_and_validates_utf8() {
        let offline = DrmSpec {
            offline_key_set: Some(b"eme-session-42"),
            ..empty_spec()
        };
        assert!(validate_drm_spec(offline).is_ok());
        assert_eq!(
            decode_offline_session_id(b"eme-session-42").unwrap(),
            "eme-session-42"
        );

        let non_utf8 = DrmSpec {
            offline_key_set: Some(&[0xff, 0xfe, 0xfd]),
            ..empty_spec()
        };
        assert!(validate_drm_spec(non_utf8).is_err());
        assert!(decode_offline_session_id(&[]).is_err());
    }

    #[test]
    fn routes_license_and_provisioning_endpoints_and_checks_response_limits() {
        let spec = DrmSpec {
            license_url: Some("https://drm.example.com/license"),
            provisioning_url: Some("https://drm.example.com/provision"),
            max_response_bytes: 1024,
            ..empty_spec()
        };

        assert_eq!(
            endpoint_for_message(spec, MessageKind::LicenseRequest).unwrap(),
            "https://drm.example.com/license"
        );
        assert_eq!(
            endpoint_for_message(spec, MessageKind::LicenseRenewal).unwrap(),
            "https://drm.example.com/license"
        );
        assert_eq!(
            endpoint_for_message(spec, MessageKind::LicenseRelease).unwrap(),
            "https://drm.example.com/license"
        );
        assert_eq!(
            endpoint_for_message(spec, MessageKind::IndividualizationRequest).unwrap(),
            "https://drm.example.com/provision"
        );
        assert!(validate_response_size(1024, spec.max_response_bytes).is_ok());
        assert!(validate_response_size(1025, spec.max_response_bytes).is_err());
    }

    #[test]
    fn default_content_type_and_capability_helpers() {
        assert_eq!(
            default_content_type(KEY_SYSTEM_CLEARKEY, &[]),
            Some("application/json")
        );
        assert_eq!(
            default_content_type(KEY_SYSTEM_WIDEVINE, &[]),
            Some("application/octet-stream")
        );
        assert_eq!(
            default_content_type(
                KEY_SYSTEM_WIDEVINE,
                &[(
                    String::from("content-type"),
                    String::from("application/custom")
                )]
            ),
            None
        );
        assert_eq!(
            robustness_for_key_system(KEY_SYSTEM_WIDEVINE),
            WIDEVINE_DEFAULT_ROBUSTNESS
        );
        assert_eq!(robustness_for_key_system(KEY_SYSTEM_CLEARKEY), "");
        assert!(offline_init_data_types(KEY_SYSTEM_FAIRPLAY).contains(&"sinf"));
        assert!(offline_init_data_types(KEY_SYSTEM_CLEARKEY).contains(&"keyids"));
        assert_ne!(OFFLINE_PROBE_KEY_SYSTEMS, [] as [&str; 0]);
        assert_ne!(VIDEO_CONTENT_TYPES, [] as [&str; 0]);
        assert_ne!(AUDIO_CONTENT_TYPES, [] as [&str; 0]);
    }

    #[test]
    fn evaluates_key_statuses_for_fatal_and_usable_states() {
        assert_eq!(
            evaluate_key_statuses(["usable", "expired"]),
            KeyStatusOutcome::Ok
        );
        assert_eq!(
            evaluate_key_statuses(["status-pending"]),
            KeyStatusOutcome::Ok
        );
        assert!(matches!(
            evaluate_key_statuses(["internal-error"]),
            KeyStatusOutcome::Fatal(_)
        ));
        assert!(matches!(
            evaluate_key_statuses(["usable", "output-restricted"]),
            KeyStatusOutcome::Fatal(_)
        ));
        assert!(matches!(
            evaluate_key_statuses(["expired"]),
            KeyStatusOutcome::Fatal(_)
        ));
    }
}
