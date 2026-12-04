//! Integration tests for the default Tokio runtime installed by `waterui-backend-core`.

#![cfg(all(feature = "tokio", not(target_arch = "wasm32")))]

use std::time::Duration;

use waterui_backend_core::task::{
    TokioRuntimeAlreadyInitialized, enter_main_thread_context, init_main_thread_runtime,
    set_tokio_handle, spawn, tokio_handle,
};

#[test]
fn default_runtime_installs_global_executor_and_main_thread_context() {
    assert!(tokio::runtime::Handle::try_current().is_err());

    let guard_a = init_main_thread_runtime();
    let expected_id = tokio_handle().id();

    // Synchronous main-thread code observes the active Tokio context.
    assert_eq!(tokio::runtime::Handle::current().id(), expected_id);

    // Late custom handle injection fails cleanly.
    let second = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build auxiliary runtime");
    assert_eq!(
        set_tokio_handle(second.handle().clone()),
        Err(TokioRuntimeAlreadyInitialized)
    );

    // `waterui::task::spawn` runs on the Tokio runtime with both timer and I/O drivers active.
    let task = spawn(async move {
        assert_eq!(tokio::runtime::Handle::current().id(), expected_id);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener on Tokio I/O driver");
        listener
            .local_addr()
            .expect("bound listener has local address")
            .port()
    });
    let port = tokio_handle().block_on(task);
    assert_ne!(port, 0);

    // Overlapping guards on the same thread may drop out of order without tripping
    // Tokio's LIFO `EnterGuard` panic, and the context exits once the last guard drops.
    let guard_b = enter_main_thread_context();
    drop(guard_a);
    assert_eq!(tokio::runtime::Handle::current().id(), expected_id);
    drop(guard_b);
    assert!(tokio::runtime::Handle::try_current().is_err());
}
