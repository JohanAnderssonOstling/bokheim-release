use super::task::{owned_task, BackendTask};
use super::{BackendExecutorError, BackendFuture, BackendOutput, BackendSend, timed_out};
use std::io;
use std::future::{poll_fn, Future};
use std::sync::{Mutex, PoisonError};
use std::thread;
use tokio::runtime::{Handle, Runtime};

static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);

fn runtime_handle() -> Result<Handle, BackendExecutorError> {
    let mut runtime = RUNTIME.lock().unwrap_or_else(PoisonError::into_inner);
    if runtime.is_none() {
        *runtime = Some(tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("bokheim-async").enable_all().build()?);
    }
    Ok(runtime.as_ref().expect("backend runtime is initialized").handle().clone())
}

pub fn initialize() -> Result<(), BackendExecutorError> {
    runtime_handle().map(|_| ())
}

/// Poll on the caller's task while providing Tokio's I/O context.
pub async fn with_io_context<T>(future: impl Future<Output = T>) -> T {
    let handle = runtime_handle().expect("could not initialize the backend runtime");
    futures_util::pin_mut!(future);
    poll_fn(|cx| {
        let _runtime = handle.enter();
        future.as_mut().poll(cx)
    })
    .await
}

pub fn spawn<T: BackendOutput>(future: impl BackendFuture<T>) -> BackendTask<T> {
    let (task, runner) = owned_task(future);
    runtime_handle().expect("could not initialize the backend runtime").spawn(runner);
    task
}

pub fn spawn_detached(future: impl BackendFuture<()>) {
    runtime_handle().expect("could not initialize the backend runtime").spawn(future);
}

/// Run independent synchronous work on the backend blocking pool.
pub async fn run_blocking<T: BackendOutput>(operation: impl FnOnce() -> T + BackendSend + 'static) -> Result<T, BackendExecutorError> {
    run_blocking_on(runtime_handle()?, Box::new(operation)).await
}

pub fn dispatch_storage(operation: impl FnOnce() + Send + 'static) -> Result<(), BackendExecutorError> {
    runtime_handle()?.spawn_blocking(operation);
    Ok(())
}

pub fn storage_cleanup(operation: impl FnOnce() + Send + 'static) {
    let _ = dispatch_storage(operation);
}

pub fn block_on<T>(future: impl Future<Output = T>) -> T {
    runtime_handle().expect("could not initialize the backend runtime").block_on(future)
}

// Share Tokio's task machinery between operations with the same result type.
async fn run_blocking_on<T: BackendOutput>(handle: Handle, operation: Box<dyn FnOnce() -> T + Send>) -> Result<T, BackendExecutorError> {
    handle.spawn_blocking(operation).await.map_err(|error| format!("backend blocking task failed: {error}").into())
}

pub async fn sleep(duration: std::time::Duration) -> Result<(), BackendExecutorError> {
    tokio::time::sleep(duration).await;
    Ok(())
}

pub async fn timeout<T>(duration: std::time::Duration, future: impl Future<Output = T>) -> io::Result<T> {
    tokio::time::timeout(duration, future).await.map_err(|_| timed_out())
}

/// Report available CPU capacity; callers choose their own concurrency limits.
pub fn available_parallelism() -> usize {
    thread::available_parallelism().map(|count| count.get()).unwrap_or(1)
}
