//! Build-script code generation for `WaterUI` icon set crates.

pub mod icons;

use std::{env, fs, path::Path};

use heck::{ToShoutySnakeCase, ToSnakeCase};

/// Resolves the build input source for an icon set crate.
///
/// The vendored file under the crate's `data/` directory is the only default.
/// That data is checked into the repository so icon crates build offline and
/// reproducibly; a build script must never reach for the network on a plain
/// checkout. The `override_env` variable exists solely for re-vendoring a new
/// upstream version, takes precedence when set, and may name either a local
/// file path or an HTTP(S) URL.
///
/// # Errors
///
/// Returns an error naming the missing file, the upstream URL it is vendored
/// from, and the override variable when the vendored file is absent and no
/// override is set.
pub fn resolve_source(
    vendored: &Path,
    override_env: &str,
    upstream_url: &str,
) -> Result<String, String> {
    if let Ok(source) = env::var(override_env) {
        return Ok(source);
    }
    if vendored.exists() {
        return Ok(vendored.display().to_string());
    }
    Err(format!(
        "vendored icon data is missing at {}. \
         This file is tracked in the repository so the build is offline and deterministic, \
         so a checkout without it is incomplete. \
         Re-vendor it from {upstream_url}, or set {override_env} to a local file path or URL.",
        vendored.display()
    ))
}

/// Returns whether the source points at an HTTP(S) URL.
#[must_use]
pub fn is_http_url(source: &str) -> bool {
    has_prefix_ignore_ascii_case(source, "http://")
        || has_prefix_ignore_ascii_case(source, "https://")
}

/// Loads text from either a local file or a cached HTTP(S) source.
///
/// # Errors
///
/// Returns an error if the cached file, local file, or HTTP download cannot be read.
pub fn load_cached_text(
    source: &str,
    cache_path: &Path,
    description: &str,
) -> Result<String, String> {
    if is_http_url(source) {
        if cache_path.exists() {
            return fs::read_to_string(cache_path)
                .map_err(|error| format!("Failed to read cached {description}: {error}"));
        }
        let content = fetch_text(source, description)?;
        let _ = fs::write(cache_path, &content);
        Ok(content)
    } else {
        fs::read_to_string(source)
            .map_err(|error| format!("Failed to read {description} from {source}: {error}"))
    }
}

/// Fetches text from either a local file or an HTTP(S) source.
///
/// # Errors
///
/// Returns an error if the HTTP request fails or the local file cannot be read.
pub fn fetch_text(source: &str, description: &str) -> Result<String, String> {
    if is_http_url(source) {
        tracing::debug!(description, source, "Downloading build input");
        ureq::get(source)
            .call()
            .map_err(|error| format!("Download failed: {error}"))?
            .into_body()
            .read_to_string()
            .map_err(|error| format!("Failed to read response: {error}"))
    } else {
        tracing::debug!(description, source, "Reading local build input");
        fs::read_to_string(source).map_err(|error| format!("Failed to read file: {error}"))
    }
}

/// Converts a source name into a Rust constant identifier.
#[must_use]
pub fn rust_const_name(name: &str) -> String {
    let shouty = name.to_shouty_snake_case();
    if shouty.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        format!("ICON_{shouty}")
    } else {
        shouty
    }
}

/// Converts a source name into a Rust function identifier.
#[must_use]
pub fn rust_fn_name(name: &str) -> String {
    let snake = name.to_snake_case();
    let candidate = if snake.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        || matches!(snake.as_str(), "crate" | "self" | "super")
    {
        format!("icon_{snake}")
    } else {
        snake
    };

    if matches!(candidate.as_str(), "crate" | "self" | "super") {
        format!("icon_{candidate}")
    } else {
        format!("r#{candidate}")
    }
}

/// Returns whether a kebab-case icon name represents a directional icon that
/// should mirror horizontally under right-to-left layout by default.
#[must_use]
pub fn is_directional_icon(name: &str) -> bool {
    let has = |token: &str| name.split('-').any(|part| part == token);

    if has("left") && has("right") {
        return false;
    }
    if has("vertical") {
        return false;
    }

    let excluded_tokens = [
        "arrange", "bench", "border", "car", "decimals", "float", "hand", "moon", "mouse",
        "picture", "queue", "resize", "rotate", "set", "slash", "weather",
    ];
    if excluded_tokens.iter().any(|token| has(token)) {
        return false;
    }
    if has("to") && has("back") {
        return false;
    }
    if has("source") && has("commit") {
        return false;
    }
    if has("align") && (has("left") || has("right")) {
        return false;
    }
    if (has("fast") || has("rewind"))
        && name
            .split('-')
            .any(|part| part.parse::<u32>().is_ok_and(|value| value >= 5))
    {
        return false;
    }
    if has("send") && (has("check") || has("clock") || has("lock")) {
        return false;
    }
    if has("screen") && has("share") {
        return false;
    }

    if has("left") || has("right") {
        return true;
    }
    if [
        "undo", "redo", "reply", "indent", "outdent", "login", "logout", "rewind",
    ]
    .into_iter()
    .any(has)
    {
        return true;
    }
    if has("log") && (has("in") || has("out")) {
        return true;
    }
    if has("sign") && (has("in") || has("out")) {
        return true;
    }
    if has("exit") && has("to") {
        return true;
    }
    if has("back") || has("backward") || has("forward") || has("forwarded") {
        return true;
    }
    if has("send") || has("share") {
        return true;
    }
    if has("next") || has("prev") || has("previous") || has("first") || has("last") {
        return true;
    }
    (has("start") || has("end"))
        && (has("align") || has("list") || has("between") || has("horizontal"))
}

fn has_prefix_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
}

#[cfg(test)]
mod tests {
    use super::is_directional_icon;

    #[test]
    fn classifies_directional_icons() {
        for name in [
            "arrow-left",
            "arrow-right",
            "arrow-up-left",
            "arrow-down-right",
            "chevron-left",
            "chevron-right",
            "chevrons-left",
            "circle-chevron-right",
            "corner-down-left",
            "move-right",
            "undo",
            "undo-2",
            "redo",
            "redo-dot",
            "reply",
            "reply-all",
            "send",
            "send-horizontal",
            "share-2",
            "log-in",
            "log-out",
            "login",
            "logout",
            "fast-forward",
            "rewind",
            "skip-back",
            "skip-forward",
            "step-back",
            "step-forward",
            "backward-step",
            "forward-step",
            "list-indent-increase",
            "list-indent-decrease",
            "format-indent-increase",
            "format-indent-decrease",
            "text-align-start",
            "text-align-end",
            "align-start-horizontal",
            "align-end-horizontal",
            "page-first",
            "page-last",
            "page-next",
            "page-previous",
            "chevron-first",
            "chevron-last",
            "exit-to-app",
            "toggle-left",
            "toggle-right",
            "arrow-right-from-bracket",
            "arrow-right-to-bracket",
            "angle-left",
            "angles-right",
            "caret-left",
            "caret-right",
        ] {
            assert!(is_directional_icon(name), "expected directional: {name}");
        }
    }

    #[test]
    fn excludes_non_directional_and_ambiguous_icons() {
        for name in [
            "house",
            "settings",
            "trash",
            "star",
            "arrow-up",
            "arrow-down",
            "chevron-up",
            "chevron-down",
            "arrow-left-right",
            "arrow-right-left",
            "chevrons-left-right",
            "backpack",
            "copyright",
            "copyleft",
            "bright",
            "flashlight",
            "printer",
            "rotate-left",
            "rotate-right",
            "rotate-ccw",
            "rotate-cw",
            "align-start-vertical",
            "align-end-vertical",
            "format-align-left",
            "format-align-right",
            "align-horizontal-left",
            "border-left",
            "decimals-arrow-left",
            "decimals-arrow-right",
            "fast-forward-10",
            "rewind-30",
            "send-to-back",
            "arrange-send-backward",
            "arrange-bring-forward",
            "flip-to-back",
            "hand-pointing-left",
            "mouse-left-click",
            "moon-first-quarter",
            "moon-last-quarter",
            "car-back",
            "bench-back",
            "slash-forward",
            "source-commit-next-local",
            "screen-share",
            "send-check",
            "send-lock",
            "send-clock",
        ] {
            assert!(
                !is_directional_icon(name),
                "expected non-directional: {name}"
            );
        }
    }
}
