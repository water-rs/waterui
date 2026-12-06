//! Every rendering catalog entry the crate's features enable has a case.

use std::collections::BTreeSet;

use object::{Object as _, ObjectSection as _};
use waterui_meta::catalog::{CATALOG_META_NAME, decode_catalog};
use waterui_meta::{DIR_SECTION, PREVIEW_META_PREFIX, PreviewMeta, dir_records};

#[cfg(debug_assertions)]
#[test]
fn every_enabled_rendering_entry_has_a_case() {
    let exe = std::env::current_exe().expect("current_exe resolves");
    let bytes = std::fs::read(exe).expect("read the test binary");
    let file = object::File::parse(&*bytes).expect("parse the test binary");
    let mut catalog = Vec::new();
    let mut covered = BTreeSet::new();
    for section in file.sections() {
        if !matches!(section.name(), Ok(DIR_SECTION | "__wmeta")) {
            continue;
        }
        let data = section.data().expect("read the metadata directory");
        for record in dir_records(data) {
            if record.name == CATALOG_META_NAME.as_bytes() {
                catalog.push(decode_catalog(record.payload).expect("catalog record decodes"));
            } else if record.name.starts_with(PREVIEW_META_PREFIX.as_bytes()) {
                let preview =
                    PreviewMeta::from_payload(record.payload).expect("preview record decodes");
                let component = preview
                    .component()
                    .unwrap_or_else(|| panic!("`{}` names no component", preview.name()));
                covered.insert(component.to_owned());
            }
        }
    }
    assert_eq!(catalog.len(), 1, "one catalog record");
    let missing: Vec<&str> = catalog[0]
        .iter()
        .filter(|entry| entry.renders() && entry.enabled() && !covered.contains(entry.name()))
        .map(|entry| entry.name())
        .collect();
    assert!(
        missing.is_empty(),
        "rendering entries without a case: {missing:?}"
    );
}
