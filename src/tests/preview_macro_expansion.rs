//! Compile- and link-level coverage for `#[preview]` expansions.
//!
//! Verifies that:
//! - sibling private modules can both define `#[preview] fn card()` without
//!   link collisions;
//! - optional `width` / `height` frame arguments combine with parameter
//!   defaults and round-trip through `.wmeta`;
//! - each preview emits a self-describing `waterui_meta_preview_*` record
//!   carrying `(symbol, name, module_path, file, line, frame_size)`;
//! - release builds (`not(debug_assertions)`) emit neither preview symbols nor
//!   `.wmeta` preview records.

use waterui::prelude::*;
use waterui::preview;

mod alpha {
    use waterui::prelude::*;
    use waterui::preview;

    pub const CARD_LINE: u32 = line!() + 2;
    #[preview]
    fn card() -> impl View {
        text("alpha card")
    }
}

mod beta {
    use waterui::prelude::*;
    use waterui::preview;

    pub const CARD_LINE: u32 = line!() + 2;
    #[preview(width = 320, height = 240)]
    fn card() -> impl View {
        text("beta card")
    }
}

const PARAM_LINE: u32 = line!() + 2;
#[preview(width = 400.5, height = 300.25, count = 3)]
fn parametrized(count: i32) -> impl View {
    text(format!("count: {count}"))
}

fn read_preview_records_from_self() -> Vec<waterui_meta::PreviewMeta> {
    use object::{Object as _, ObjectSection as _};
    use waterui_meta::{DIR_SECTION, PREVIEW_META_PREFIX, PreviewMeta, dir_records};

    let exe = std::env::current_exe().expect("current_exe resolves");
    let bytes = std::fs::read(exe).expect("read the test binary");
    let file = object::File::parse(&*bytes).expect("parse the test binary");
    let mut records = Vec::new();
    for section in file.sections() {
        let Ok(name) = section.name() else {
            continue;
        };
        if !matches!(name, DIR_SECTION | "__wmeta") {
            continue;
        }
        let Ok(data) = section.data() else {
            continue;
        };
        for record in dir_records(data) {
            if record.name.starts_with(PREVIEW_META_PREFIX.as_bytes()) {
                let meta = PreviewMeta::from_payload(record.payload)
                    .expect("preview metadata payload decodes");
                records.push(meta);
            }
        }
    }
    records
}

#[cfg(debug_assertions)]
#[test]
fn sibling_modules_emit_distinct_symbols_and_wmeta_records() {
    unsafe extern "C" {
        #[link_name = "waterui_preview_preview_macro_expansion::alpha::card"]
        fn alpha_card() -> *mut ();
        #[link_name = "waterui_preview_preview_macro_expansion::beta::card"]
        fn beta_card() -> *mut ();
        #[link_name = "waterui_preview_preview_macro_expansion::parametrized"]
        fn parametrized_entry() -> *mut ();
    }

    // Every exported C symbol resolves and returns an erased boxed AnyView.
    for entry in [alpha_card, beta_card, parametrized_entry] {
        // SAFETY: each `#[preview]` export takes no arguments and returns a
        // freshly allocated `Box<AnyView>` pointer cast to `*mut ()`.
        let ptr = unsafe { entry() };
        assert!(!ptr.is_null(), "preview entry must return a non-null view");
        // SAFETY: `ptr` was produced by `Box::into_raw(Box::new(AnyView::new(...)))`
        // in the same crate and has not been reclaimed yet.
        let _view: Box<AnyView> = unsafe { Box::from_raw(ptr.cast()) };
    }

    let records = read_preview_records_from_self();
    let find = |symbol: &str| {
        records
            .iter()
            .find(|record| record.symbol() == symbol)
            .unwrap_or_else(|| panic!("missing `.wmeta` record for `{symbol}` in {records:?}"))
    };

    let alpha = find("waterui_preview_preview_macro_expansion::alpha::card");
    assert_eq!(alpha.name(), "card");
    assert_eq!(alpha.module_path(), "preview_macro_expansion::alpha");
    assert_eq!(alpha.crate_relative_path(), "alpha::card");
    assert!(
        alpha.file().ends_with("preview_macro_expansion.rs"),
        "unexpected file: {}",
        alpha.file()
    );
    assert_eq!(alpha.line(), alpha::CARD_LINE);
    assert_eq!(alpha.frame_size(), None);

    let beta = find("waterui_preview_preview_macro_expansion::beta::card");
    assert_eq!(beta.name(), "card");
    assert_eq!(beta.module_path(), "preview_macro_expansion::beta");
    assert_eq!(beta.crate_relative_path(), "beta::card");
    assert!(
        beta.file().ends_with("preview_macro_expansion.rs"),
        "unexpected file: {}",
        beta.file()
    );
    assert_eq!(beta.line(), beta::CARD_LINE);
    assert_eq!(beta.frame_size(), Some((320.0, 240.0)));

    let param = find("waterui_preview_preview_macro_expansion::parametrized");
    assert_eq!(param.name(), "parametrized");
    assert_eq!(param.module_path(), "preview_macro_expansion");
    assert_eq!(param.crate_relative_path(), "parametrized");
    assert!(
        param.file().ends_with("preview_macro_expansion.rs"),
        "unexpected file: {}",
        param.file()
    );
    assert_eq!(param.line(), PARAM_LINE);
    assert_eq!(param.frame_size(), Some((400.5, 300.25)));
}

#[cfg(not(debug_assertions))]
#[test]
fn release_build_carries_no_preview_records() {
    let records = read_preview_records_from_self();
    assert!(
        records.is_empty(),
        "release builds must carry zero preview records, found {records:?}"
    );
}
