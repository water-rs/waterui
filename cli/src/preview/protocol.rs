//! Preview export symbol naming and `.wmeta` preview record lookup.

use eyre::{Result, bail};
use waterui_meta::{PREVIEW_EXPORT_PREFIX, PreviewMeta};

/// Convert a crate name and preview function path to its module-unique C
/// export symbol.
///
/// Examples:
/// - `sidebar` in crate `my-crate` -> `waterui_preview_my_crate::sidebar`
/// - `dashboard::admin::card_preview` in crate `my-crate`
///   -> `waterui_preview_my_crate::dashboard::admin::card_preview`
/// - `crate::dashboard::card` in crate `my-crate`
///   -> `waterui_preview_my_crate::dashboard::card`
/// - `my_crate::dashboard::card` in crate `my-crate`
///   -> `waterui_preview_my_crate::dashboard::card`
///
/// # Panics
///
/// Panics if `function_path` is empty or contains an empty path segment.
#[must_use]
pub fn function_path_to_symbol(crate_name: &str, function_path: &str) -> String {
    let crate_name = crate_name.replace('-', "_");
    let trimmed = function_path
        .strip_prefix("crate::")
        .unwrap_or(function_path);
    assert!(
        !trimmed.is_empty() && trimmed.split("::").all(|segment| !segment.is_empty()),
        "preview function path must end with a function name"
    );
    let crate_prefix = format!("{crate_name}::");
    if trimmed.starts_with(&crate_prefix) {
        format!("{PREVIEW_EXPORT_PREFIX}{trimmed}")
    } else {
        format!("{PREVIEW_EXPORT_PREFIX}{crate_name}::{trimmed}")
    }
}

/// Resolve a user-supplied preview target query against `.wmeta` preview
/// records discovered from the compiled artifact.
///
/// Matches in order:
/// 1. Exact export symbol match (`record.symbol() == query`).
/// 2. Exact qualified path match (`<crate>::<path>`, accepting optional
///    leading `crate::` or `<crate>::`).
/// 3. Unique suffix / short-name match within `crate_name` (e.g. `card` or
///    `admin::card`), failing with every matching path and `file:line` when
///    ambiguous.
///
/// # Errors
/// Returns an error when no matching preview record exists or when a short
/// query matches multiple previews across modules.
pub fn resolve_preview_record<'a>(
    records: &'a [PreviewMeta],
    crate_name: &str,
    query: &str,
) -> Result<&'a PreviewMeta> {
    if let Some(record) = records.iter().find(|record| record.symbol() == query) {
        return Ok(record);
    }

    let normalized_crate = crate_name.replace('-', "_");
    let crate_records: Vec<&PreviewMeta> = records
        .iter()
        .filter(|record| record.crate_name() == normalized_crate)
        .collect();

    let expected_symbol = function_path_to_symbol(&normalized_crate, query);
    if let Some(record) = crate_records
        .iter()
        .copied()
        .find(|record| record.symbol() == expected_symbol)
    {
        return Ok(record);
    }

    let suffix = format!("::{query}");
    let matches: Vec<&PreviewMeta> = crate_records
        .iter()
        .copied()
        .filter(|record| record.name() == query || record.full_path().ends_with(&suffix))
        .collect();

    match matches.as_slice() {
        [single] => Ok(*single),
        [] => {
            if crate_records.is_empty() {
                bail!("no `#[preview]` functions found in crate `{normalized_crate}`");
            }
            let available = crate_records
                .iter()
                .map(|record| {
                    format!(
                        "  {} ({}:{})",
                        record.crate_relative_path(),
                        record.file(),
                        record.line()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "no `#[preview]` matching `{query}` found in crate `{normalized_crate}`; available previews:\n{available}"
            );
        }
        many => {
            let candidates = many
                .iter()
                .map(|record| {
                    format!(
                        "  {} ({}:{})",
                        record.crate_relative_path(),
                        record.file(),
                        record.line()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "preview target `{query}` is ambiguous in crate `{normalized_crate}`; qualify one of:\n{candidates}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(module_path: &str, name: &str, file: &str, line: u32) -> PreviewMeta {
        PreviewMeta::new(
            format!("{PREVIEW_EXPORT_PREFIX}{module_path}::{name}"),
            name.to_string(),
            module_path.to_string(),
            file.to_string(),
            line,
            None,
        )
    }

    #[test]
    fn function_path_to_symbol_preserves_module_path() {
        assert_eq!(
            function_path_to_symbol("my_crate", "sidebar"),
            "waterui_preview_my_crate::sidebar"
        );
        assert_eq!(
            function_path_to_symbol("my-crate", "dashboard::admin::card_preview"),
            "waterui_preview_my_crate::dashboard::admin::card_preview"
        );
        assert_eq!(
            function_path_to_symbol("my-crate", "crate::dashboard::card"),
            "waterui_preview_my_crate::dashboard::card"
        );
        assert_eq!(
            function_path_to_symbol("my-crate", "my_crate::dashboard::card"),
            "waterui_preview_my_crate::dashboard::card"
        );
    }

    #[test]
    fn resolve_preview_record_disambiguates_sibling_modules() {
        let records = vec![
            sample_record("my_crate::alpha", "card", "src/alpha.rs", 12),
            sample_record("my_crate::beta", "card", "src/beta.rs", 24),
            sample_record("my_crate::views", "sidebar", "src/views.rs", 8),
        ];

        assert_eq!(
            resolve_preview_record(&records, "my-crate", "alpha::card")
                .expect("qualified alpha::card resolves")
                .symbol(),
            "waterui_preview_my_crate::alpha::card"
        );
        assert_eq!(
            resolve_preview_record(&records, "my-crate", "beta::card")
                .expect("qualified beta::card resolves")
                .symbol(),
            "waterui_preview_my_crate::beta::card"
        );
        assert_eq!(
            resolve_preview_record(&records, "my-crate", "sidebar")
                .expect("unique short name resolves")
                .symbol(),
            "waterui_preview_my_crate::views::sidebar"
        );

        let error = resolve_preview_record(&records, "my-crate", "card")
            .expect_err("ambiguous short name fails");
        let message = error.to_string();
        assert!(message.contains("alpha::card"), "{message}");
        assert!(message.contains("src/alpha.rs:12"), "{message}");
        assert!(message.contains("beta::card"), "{message}");
        assert!(message.contains("src/beta.rs:24"), "{message}");
    }
}
