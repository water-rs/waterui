//! Fixture for `ArtifactSymbols::preview_records`: two sibling private
//! modules both defining `card` with `.wmeta` records and module-disambiguated
//! export symbols, gated on `cfg(debug_assertions)`.

macro_rules! emit_preview_fixture {
    ($fn_name:expr, $frame_size:expr) => {
        #[cfg(debug_assertions)]
        const _: () = {
            const SYMBOL: &str =
                ::core::concat!("waterui_preview_", ::core::module_path!(), "::", $fn_name);
            const RECORD_NAME: &[u8] = ::core::concat!(
                "waterui_meta_preview_",
                ::core::module_path!(),
                "::",
                $fn_name
            )
            .as_bytes();
            const FIELDS: waterui_meta::PreviewFields<'static> = waterui_meta::PreviewFields::new(
                SYMBOL,
                $fn_name,
                ::core::module_path!(),
                ::core::file!(),
                ::core::line!(),
            )
            .frame_size($frame_size);
            const PAYLOAD_LEN: usize = waterui_meta::preview_payload_len(FIELDS);
            const PAYLOAD: [u8; PAYLOAD_LEN] = waterui_meta::preview_payload::<PAYLOAD_LEN>(FIELDS);
            const ENTRY_LEN: usize = RECORD_NAME.len() + PAYLOAD_LEN + 2;

            waterui_meta::dir_static! {
                #[allow(non_upper_case_globals)]
                static waterui_meta_preview_record: [u8; ENTRY_LEN] =
                    waterui_meta::dir_entry::<ENTRY_LEN>(RECORD_NAME, &PAYLOAD);
            }

            #[unsafe(export_name = ::core::concat!(
                                        "waterui_preview_",
                                        ::core::module_path!(),
                                        "::",
                                        $fn_name
                                    ))]
            pub unsafe extern "C" fn __waterui_preview_entry() {}
        };
    };
}

mod alpha {
    emit_preview_fixture!("card", None);
}

mod beta {
    emit_preview_fixture!("card", Some((320.0, 240.0)));
}
