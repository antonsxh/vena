//! matrix-rust-sdk behind a handful of C functions.
//!
//! `vena_call` and `vena_next` leave their JSON in a buffer of the calling thread and return its
//! length; `vena_take` copies it out. No memory changes hands, so there is nothing to free.

mod error;
mod host;
mod ops;
mod picture;
mod platform;
mod session;
mod timeline;
mod verify;

use std::{
    cell::RefCell,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::{
    error::{OpError, envelope},
    host::Engine,
};

struct Bridge {
    runtime: tokio::runtime::Runtime,
    engine: Arc<Engine>,
    events: Mutex<Receiver<Value>>,
    sender: Sender<Value>,
    submitted: Mutex<JoinSet<()>>,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

thread_local! {
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn put(value: &Value) -> i64 {
    let bytes = value.to_string().into_bytes();
    let len = bytes.len() as i64;
    OUT.with(|out| *out.borrow_mut() = bytes);
    len
}

fn failure(code: &'static str, message: impl Into<String>) -> i64 {
    put(&envelope(Err(OpError::new(code, message))))
}

/// # Safety
/// `ptr` must point to `len` readable bytes, or `len` must be 0.
unsafe fn json_in(ptr: *const u8, len: usize) -> Option<Value> {
    if ptr.is_null() || len == 0 {
        return None;
    }
    // SAFETY: promised by the caller.
    serde_json::from_slice(unsafe { std::slice::from_raw_parts(ptr, len) }).ok()
}

fn bridge(config: &Value) -> Result<Bridge, OpError> {
    let folder = config["data_dir"].as_str().ok_or_else(|| OpError::invalid("no data folder"))?;
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
    let (sender, receiver) = channel();
    let engine = Arc::new(Engine::new(std::path::absolute(folder)?, sender.clone())?);
    let submitted = Mutex::new(JoinSet::new());
    Ok(Bridge { runtime, engine, events: Mutex::new(receiver), sender, submitted })
}

/// Prepares the library. Leaves an envelope to take; touches neither network nor account.
///
/// # Safety
/// `ptr` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_open(ptr: *const u8, len: usize) -> i64 {
    // SAFETY: promised by the caller.
    let Some(config) = (unsafe { json_in(ptr, len) }) else {
        return failure("invalid_args", "the configuration is not JSON");
    };
    match catch_unwind(|| bridge(&config)) {
        Ok(Ok(bridge)) => match BRIDGE.set(bridge) {
            Ok(()) => put(&envelope(Ok(Value::Null))),
            Err(_) => failure("internal", "opened twice"),
        },
        Ok(Err(error)) => put(&envelope(Err(error))),
        Err(_) => failure("internal", "the Matrix library panicked"),
    }
}

/// Completes a request with what only the calling process knows.
fn prepare(request: &mut Value) {
    // The hosting process may live in another folder.
    for path in ["/args/path", "/policy/root"] {
        if let Some(value) = request.pointer_mut(path)
            && let Some(text) = value.as_str().filter(|p| !p.is_empty())
            && let Ok(full) = std::path::absolute(text)
        {
            *value = json!(full);
        }
    }
    // Chosen before the call is handed on, so that repeating it cannot send twice.
    if request["op"].as_str().is_some_and(ops::is_send)
        && request.pointer("/args/txn_id").is_none()
        && let Ok(id) = session::random_hex()
    {
        request["args"]["txn_id"] = json!(format!("vena{}", &id[..24]));
    }
}

/// Runs a request as a task, so that a panic in the SDK becomes an error and not the end.
async fn answer(engine: Arc<Engine>, request: Value) -> Value {
    let task = tokio::spawn(async move { engine.call(&request).await });
    let panicked = |_| envelope(Err(OpError::new("internal", "the Matrix library panicked")));
    task.await.unwrap_or_else(panicked)
}

/// Runs one operation to its end.
///
/// # Safety
/// `ptr` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_call(ptr: *const u8, len: usize) -> i64 {
    // SAFETY: promised by the caller.
    let Some(mut request) = (unsafe { json_in(ptr, len) }) else {
        return failure("invalid_args", "the request is not JSON");
    };
    let Some(bridge) = BRIDGE.get() else { return failure("internal", "not opened") };
    prepare(&mut request);
    put(&bridge.runtime.block_on(answer(bridge.engine.clone(), request)))
}

/// Starts one operation and returns at once. Its outcome arrives through `vena_next` as
/// `{"type": "reply", "tag": <the request's tag>, "reply": <envelope>}`.
///
/// # Safety
/// `ptr` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_submit(ptr: *const u8, len: usize) -> i32 {
    // SAFETY: promised by the caller.
    let Some(mut request) = (unsafe { json_in(ptr, len) }) else { return -1 };
    let Some(bridge) = BRIDGE.get() else { return -1 };
    prepare(&mut request);
    let (engine, sender) = (bridge.engine.clone(), bridge.sender.clone());
    let mut submitted = bridge.submitted.lock().unwrap_or_else(|e| e.into_inner());
    while submitted.try_join_next().is_some() {}
    submitted.spawn_on(
        async move {
            let tag = request["tag"].take();
            let reply = answer(engine, request).await;
            let _ = sender.send(json!({ "type": "reply", "tag": tag, "reply": reply }));
        },
        bridge.runtime.handle(),
    );
    0
}

/// Starts delivering live events to `vena_next`.
///
/// # Safety
/// `ptr` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_follow(ptr: *const u8, len: usize) -> i32 {
    // SAFETY: promised by the caller.
    let Some(mut request) = (unsafe { json_in(ptr, len) }) else { return -1 };
    let Some(bridge) = BRIDGE.get() else { return -1 };
    request["op"] = json!("follow");
    let engine = bridge.engine.clone();
    bridge.runtime.spawn(async move { engine.follow(request).await });
    0
}

/// Waits up to `timeout_ms` for a live event: its length, 0 for none, -1 when there are no more.
#[unsafe(no_mangle)]
pub extern "C" fn vena_next(timeout_ms: u64) -> i64 {
    let Some(bridge) = BRIDGE.get() else { return -1 };
    let events = bridge.events.lock().unwrap_or_else(|e| e.into_inner());
    match events.recv_timeout(Duration::from_millis(timeout_ms)) {
        Ok(event) => put(&event),
        Err(RecvTimeoutError::Timeout) => 0,
        Err(RecvTimeoutError::Disconnected) => -1,
    }
}

/// Copies this thread's last JSON into `out` and returns how many bytes it wrote.
///
/// # Safety
/// `out` must point to `cap` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_take(out: *mut u8, cap: usize) -> i64 {
    OUT.with(|buffer| {
        let bytes = std::mem::take(&mut *buffer.borrow_mut());
        let len = bytes.len().min(cap);
        if len > 0 && !out.is_null() {
            // SAFETY: `len` is at most `cap`, and our buffer cannot overlap the caller's.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, len) };
        }
        len as i64
    })
}

/// Lets go of the account: ends waits, finishes every other call, stops syncing and releases the
/// lock. The outcomes of submitted operations are ready for `vena_next` when it returns.
#[unsafe(no_mangle)]
pub extern "C" fn vena_close() {
    let Some(bridge) = BRIDGE.get() else { return };
    let submitted =
        std::mem::take(&mut *bridge.submitted.lock().unwrap_or_else(|e| e.into_inner()));
    let close = async {
        bridge.engine.end_waits();
        submitted.join_all().await;
        bridge.engine.stop().await;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| bridge.runtime.block_on(close)));
}
