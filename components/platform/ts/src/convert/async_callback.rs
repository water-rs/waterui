//! Asynchronous Rust functions TypeScript awaits.
//!
//! The closure is registered like any other callback and wrapped by
//! `makeAsyncCallback(id)`, which returns a promise and passes its `resolve`
//! and `reject` ahead of the argument. The future runs on the local executor
//! and settles the promise when it completes.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::pin::Pin;
use std::rc::Rc;

use executor_core::AnyLocalExecutorTask;
use waterui_ts_engine::{JsError, JsFunction, JsValue};
use waterui_ts_schema::{TsType, TypeSchema};

use super::{FromJs, IntoJs};
use crate::bridge::{Bridge, WeakBridge};
use crate::error::kind_of;

type LocalFuture<T> = Pin<Box<dyn Future<Output = Result<T, waterui_core::Error>>>>;

/// An asynchronous Rust function in a props type, which TypeScript calls as
/// one returning a promise: `(arg0: A) => Promise<T>`.
///
/// `Ok` resolves the promise and `Err` rejects it with an `Error` carrying the
/// message. Unmounting the module the function was handed to cancels the
/// futures still running. A function that needs several values takes a struct
/// deriving `TsType`; one that needs none takes `()`.
///
/// The futures run on the main thread, so blocking work inside one stalls the
/// interface: await it from a thread pool instead.
///
/// ```
/// use waterui_ts::AsyncCallback;
///
/// # async fn fetch_name(id: u32) -> Result<String, std::io::Error> { Ok(id.to_string()) }
/// let load_name = AsyncCallback::new(async |id: u32| fetch_name(id).await);
/// # let _: AsyncCallback<u32, String> = load_name;
/// ```
pub struct AsyncCallback<A, T>(Rc<dyn Fn(A) -> LocalFuture<T>>);

impl<A: 'static, T: 'static> AsyncCallback<A, T> {
    /// Wraps an asynchronous closure.
    pub fn new<E>(function: impl AsyncFn(A) -> Result<T, E> + 'static) -> Self
    where
        E: Into<waterui_core::Error>,
    {
        let function = Rc::new(function);
        Self(Rc::new(move |argument| {
            let function = Rc::clone(&function);
            Box::pin(async move { function(argument).await.map_err(Into::into) })
        }))
    }
}

impl<A, T> Clone for AsyncCallback<A, T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<A, T> fmt::Debug for AsyncCallback<A, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncCallback").finish_non_exhaustive()
    }
}

impl<A: TsType, T: TsType> TsType for AsyncCallback<A, T> {
    const SCHEMA: TypeSchema = TypeSchema::AsyncCallback {
        argument: &A::SCHEMA,
        result: &T::SCHEMA,
    };
}

/// The calls still running, owned by the registration: a mount that goes away
/// releases its registrations, and dropping a task cancels its future.
#[derive(Default)]
struct Running {
    next: Cell<u64>,
    tasks: RefCell<BTreeMap<u64, AnyLocalExecutorTask<()>>>,
}

impl Running {
    /// Runs `future` until it completes or this value is dropped.
    fn spawn(self: &Rc<Self>, future: impl Future<Output = ()> + 'static) {
        let id = self.next.get();
        self.next.set(id + 1);
        let running = Rc::downgrade(self);
        let task = executor_core::spawn_local(async move {
            future.await;
            if let Some(running) = running.upgrade() {
                let finished = running.tasks.borrow_mut().remove(&id);
                drop(finished);
            }
        });
        self.tasks.borrow_mut().insert(id, task);
    }
}

impl<A: FromJs + 'static, T: IntoJs + 'static> IntoJs for AsyncCallback<A, T> {
    /// Registers the closure and hands JavaScript the wrapper.
    fn into_js(self, bridge: &Bridge) -> Result<JsValue, JsError> {
        let weak = bridge.downgrade();
        let running = Rc::new(Running::default());
        let handle = bridge.register_callback(move |args| {
            let bridge = upgrade(&weak)?;
            let resolve = settler(args, 0)?;
            let reject = settler(args, 1)?;
            let argument = args.get(2).unwrap_or(&JsValue::Undefined);
            let argument = A::from_js(argument, &bridge).map_err(|mut error| {
                error.set_message(format!("argument 0: {}", error.message()));
                error
            })?;
            let future = (self.0)(argument);
            let weak = weak.clone();
            running.spawn(async move {
                let result = future.await;
                let Some(bridge) = weak.upgrade() else {
                    return;
                };
                let settled = result
                    .map_err(|error| format!("{error:#}"))
                    .and_then(|value| {
                        value
                            .into_js(&bridge)
                            .map_err(|error| error.message().to_owned())
                    });
                let called = match settled {
                    Ok(value) => bridge.call(&resolve, &[value]),
                    Err(message) => bridge.call(&reject, &[JsValue::String(message)]),
                };
                if let Err(error) = called {
                    tracing::error!(%error, "settling the promise of an async Rust callback threw");
                }
            });
            Ok(JsValue::Undefined)
        })?;
        let id = handle.id();
        bridge.retain_export(Rc::new(handle))?;
        bridge.make_async_callback(id)
    }
}

fn upgrade(bridge: &WeakBridge) -> Result<Bridge, JsError> {
    bridge.upgrade().ok_or_else(|| {
        JsError::new(
            "Error",
            "the TypeScript bridge was dropped while JavaScript was calling a Rust callback",
        )
    })
}

/// One of the promise's two functions, which the wrapper passes first.
fn settler(args: &[JsValue], index: usize) -> Result<JsFunction, JsError> {
    match args.get(index) {
        Some(JsValue::Function(function)) => Ok(function.clone()),
        other => Err(JsError::conversion(format!(
            "an async callback takes the promise's functions first, found {} at position {index}",
            kind_of(other.unwrap_or(&JsValue::Undefined))
        ))),
    }
}
