//! Integration tests for injecting a caller-owned Tokio runtime handle into `waterui-backend-core`.

#![cfg(all(feature = "tokio", not(target_arch = "wasm32")))]

use waterui_backend_core::task::{
    TokioRuntimeAlreadyInitialized, init_main_thread_runtime, set_tokio_handle, spawn, tokio_handle,
};

#[test]
fn custom_tokio_handle_is_used_for_global_executor_and_main_thread_context() {
    let custom = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build custom Tokio runtime");
    let custom_id = custom.handle().id();

    set_tokio_handle(custom.handle().clone()).expect("first handle install succeeds");
    assert_eq!(
        set_tokio_handle(custom.handle().clone()),
        Err(TokioRuntimeAlreadyInitialized)
    );

    let guard = init_main_thread_runtime();
    assert_eq!(tokio_handle().id(), custom_id);
    assert_eq!(tokio::runtime::Handle::current().id(), custom_id);

    let task = spawn(async move { tokio::runtime::Handle::current().id() });
    let spawned_id = custom.block_on(task);
    assert_eq!(spawned_id, custom_id);

    drop(guard);
    assert!(tokio::runtime::Handle::try_current().is_err());
}
