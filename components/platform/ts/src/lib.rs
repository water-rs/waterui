//! `WaterUI`'s TypeScript runtime: views authored in TypeScript, driven by an
//! embedded JavaScript engine.
//!
//! The engine is selected by target: Apple platforms use the system
//! `JavaScriptCore` (`waterui-ts-engine-jsc`, zero added binary size), every
//! other platform uses `QuickJS-NG` (`waterui-ts-engine-quickjs`). [`Engine`]
//! names the selected implementation; the contract itself lives in
//! [`waterui_ts_engine`], re-exported here as [`engine`].
//!
//! watchOS is the documented asymmetry: it ships no `JavaScriptCore`, and the
//! TypeScript runtime is unsupported there.
//!
//! # What this crate is
//!
//! [`TsRuntime`] is one engine with one bundle loaded into it. The bundle is
//! the JavaScript library in `src/js` plus the application's compiled modules;
//! it publishes [`RuntimeGlobal`], and the runtime installs a [`HostTable`]
//! through it so JSX becomes real `WaterUI` views.
//!
//! Between the two sits the [`Bridge`]: the reactive seam. A JavaScript signal
//! that reaches a native view becomes a real [`Binding<T>`], an accessor
//! becomes a [`Computed<T>`], and a Rust binding handed to TypeScript becomes
//! a JavaScript signal — each one pushed in both directions, with backends
//! reading the Rust value and never crossing into the engine to `get`.
//! [`IntoJs`] and [`FromJs`] are the value half of the same seam, implementing
//! exactly the mapping [`schema`] declares.
//!
//! Materialization is lazy: a signal a TypeScript module never hands to a
//! native view creates nothing on the Rust side.
//!
//! # Bundles, at launch and over the air
//!
//! The bundle a launch runs is chosen by the [`Loader`]: the [`Baseline`]
//! built into the binary, verified against the [`Requirement`] the binary was
//! compiled with, or — with the `ota` feature — the newest verified bundle
//! in the bundle store (`BundleStore`) that has not failed, falling through
//! to the baseline. [`Launched`] is the result, carrying the environment the
//! application root renders under. `Ota` is the update client: it fetches a
//! signed manifest and the bundle it names, verifies both, and caches them
//! for the next launch. `OTA.md` beside this crate spells the contract out.
//!
//! A host that mounts a view outside an application — a `waterui-testing`
//! session, say — has no bundle loader of its
//! own: it installs the runtime [`configured_runtime`] loads from the bundle
//! the `water` CLI names in [`BUNDLE_VARIABLE`].
//!
//! [`Binding<T>`]: nami::Binding
//! [`Computed<T>`]: nami::Computed

#[cfg(target_os = "watchos")]
compile_error!(
    "waterui-ts is unsupported on watchOS: the platform has no JavaScriptCore, \
     and embedding QuickJS-NG is not supported there either. TypeScript views \
     are available on macOS, iOS, tvOS and visionOS (JavaScriptCore) and on \
     Android, Linux and Windows (QuickJS-NG) — this asymmetry is documented, \
     not faked."
);

// The `TsType`/`TsProps` derives expand to `::waterui_ts::…` for a crate that
// reaches this one directly, so the name has to resolve inside this crate too.
extern crate self as waterui_ts;

mod bridge;
mod bundle;
mod callback;
pub mod catalog;
mod cell;
mod components;
mod convert;
mod environment;
mod error;
mod host;
mod library;
mod mount;
#[cfg(feature = "ota")]
mod ota;
mod runtime;
mod runtime_global;
mod tether;
mod view;

pub use waterui_ts_engine as engine;

/// The props contract a mounted TypeScript view module is typed against.
///
/// This is `waterui-ts-schema` re-exported, so a `TsType`/`TsProps` derive on
/// a crate that consumes the facade can name `waterui::ts::schema` and find
/// every item the expansion uses.
pub use waterui_ts_schema as schema;

pub use bridge::{Bridge, MountScope, ReactiveSource, ScopeOwner, WeakBridge};
pub use bundle::{
    BUNDLE_VARIABLE, Baseline, BundleError, LaunchError, Launched, Loader, Rejection,
    RequiredModule, Requirement, configured_runtime,
};
pub use components::Components;
pub use convert::{AsyncCallback, FromJs, IntoJs, expected, support};
pub use environment::{HostLocale, THEME_TOKEN_NAMES, Theme, locale, theme, theme_interface_dts};
pub use error::{TsError, kind_of};
pub use host::HostTable;
pub use library::{LIBRARY_HALF_ENCODED, LIBRARY_HASH};
pub use mount::{Mount, NoProps, RuntimeHandle};
#[cfg(feature = "ota")]
pub use ota::{BundleStore, FetchError, MANIFEST_SIZE_LIMIT, Ota, OtaError, Outcome, StoreError};
pub use runtime::TsRuntime;
pub use runtime_global::RuntimeGlobal;
pub use view::{JsViewBuilder, ViewSlot};

/// The runtime fingerprint of this build: the JavaScript library
/// `waterui-ts` embeds and the component [`catalog`] this crate publishes,
/// under the schema format version.
///
/// This is the value the CLI-generated leaf crate writes into its
/// [`Requirement`], and the value the `water` CLI derives from the two
/// artifact statics `waterui_meta_ts_runtime_library` and
/// `waterui_meta_ts_runtime_catalog` when it builds a bundle's manifest. Both
/// are the same two constants combined by the same constructor, so a bundle
/// the CLI built for this build verifies against this binary, and one built
/// for any other does not.
pub const RUNTIME_FINGERPRINT: schema::RuntimeFingerprint =
    schema::RuntimeFingerprint::new(LIBRARY_HASH, catalog::CATALOG_HASH);

/// The JavaScript engine implementation for this target.
#[cfg(all(target_vendor = "apple", not(target_os = "watchos")))]
pub type Engine = waterui_ts_engine_jsc::JscRuntime;

/// The JavaScript engine implementation for this target.
#[cfg(not(target_vendor = "apple"))]
pub type Engine = waterui_ts_engine_quickjs::QuickJsRuntime;

#[cfg(all(test, not(target_os = "watchos")))]
mod tests {
    use crate::Engine;
    use crate::engine::{JsRuntime, JsValue};

    /// The selected engine satisfies the shared contract end to end on this
    /// target: construct, evaluate, register a host function, call it.
    #[test]
    fn selected_engine_smoke() {
        let engine = Engine::new().expect("the engine constructs");
        let value = engine
            .eval("40 + 2", "smoke.js")
            .expect("evaluating a number literal");
        assert_eq!(value, JsValue::Number(42.0));

        engine
            .register("double", |args| {
                let value = args
                    .first()
                    .and_then(JsValue::as_f64)
                    .expect("the host function receives a number");
                Ok(JsValue::from(value * 2.0))
            })
            .expect("registering a host function");
        let value = engine
            .eval("__waterui_host.double(21)", "smoke.js")
            .expect("calling the host function");
        assert_eq!(value, JsValue::Number(42.0));
    }
}
