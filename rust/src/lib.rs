//! matrix-rust-sdk behind a handful of C functions.
//!
//! `vena_call` and `vena_next` leave their JSON in a buffer of the calling thread and return its
//! length; `vena_take` copies it out. No memory changes hands, so there is nothing to free.

mod ahead;
mod error;
mod host;
mod opened;
mod ops;
mod packs;
mod picture;
mod platform;
mod serve;
mod session;
mod timeline;
mod trust;
mod verify;

use std::{
    cell::RefCell,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    time::Duration,
};

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::{
    error::{OpError, envelope},
    host::Engine,
    serve::{AbortOnDrop, Server},
};

struct Bridge {
    runtime: tokio::runtime::Runtime,
    engines: Vec<Arc<Engine>>,
    server: OnceLock<Arc<Server>>,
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

/// The accounts to open: a name for each, and the folder it lives in.
fn folders(config: &Value) -> Result<Vec<(String, PathBuf)>, OpError> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for account in config["accounts"].as_array().into_iter().flatten() {
        let name = account["name"].as_str().unwrap_or_default().to_owned();
        let folder = account["data_dir"].as_str().ok_or_else(|| OpError::invalid("no folder"))?;
        std::fs::create_dir_all(folder)?;
        // Through links too: two names for one account would get around the limits of one of them.
        let folder = dunce::canonicalize(folder)?;
        if let Some((other, _)) = out.iter().find(|(n, f)| *n == name || *f == folder) {
            return Err(OpError::invalid(format!("`{other}` and `{name}` are the same account")));
        }
        out.push((name, folder));
    }
    if out.is_empty() {
        return Err(OpError::invalid("no account"));
    }
    Ok(out)
}

impl Bridge {
    /// The account a request is for. With several, it has to say which: nothing is guessed.
    fn engine(&self, request: &Value) -> Result<Arc<Engine>, OpError> {
        let found = match (request["account"].as_str(), self.engines.as_slice()) {
            (None, [only]) => Some(only),
            (Some(name), all) => all.iter().find(|e| e.name() == name),
            (None, _) => None,
        };
        let names: Vec<&str> = self.engines.iter().map(|e| e.name()).collect();
        found.cloned().ok_or_else(|| {
            OpError::invalid(format!("`account` must be one of: {}", names.join(", ")))
        })
    }
}

fn bridge(config: &Value) -> Result<Bridge, OpError> {
    let folders = folders(config)?;
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
    let (sender, receiver) = channel();
    let mut engines = Vec::new();
    for (name, folder) in folders {
        engines.push(Arc::new(Engine::new(name, folder)?));
    }
    let submitted = Mutex::new(JoinSet::new());
    let server = OnceLock::new();
    Ok(Bridge { runtime, engines, server, events: Mutex::new(receiver), sender, submitted })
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
    let _gone = AbortOnDrop(task.abort_handle());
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
    put(&match bridge.engine(&request) {
        Ok(engine) => bridge.runtime.block_on(answer(engine, request)),
        Err(error) => envelope(Err(error)),
    })
}

/// Starts one operation and returns at once. Its outcome arrives through `vena_next` as
/// `{"type": "reply", "account": <name>, "tag": <the request's tag>, "reply": <envelope>}`.
///
/// # Safety
/// `ptr` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_submit(ptr: *const u8, len: usize) -> i32 {
    // SAFETY: promised by the caller.
    let Some(mut request) = (unsafe { json_in(ptr, len) }) else { return -1 };
    let Some(bridge) = BRIDGE.get() else { return -1 };
    prepare(&mut request);
    let (engine, sender) = (bridge.engine(&request), bridge.sender.clone());
    let mut submitted = bridge.submitted.lock().unwrap_or_else(|e| e.into_inner());
    while submitted.try_join_next().is_some() {}
    // A `wait` for a client over HTTP is counted, and ends with the client's connection.
    let asked = request.pointer("/tag/http").and_then(Value::as_u64);
    let waiting = asked.zip(bridge.server.get()).filter(|_| request["op"] == "wait");
    let (permit, engine) = match waiting.map(|(id, server)| server.may_wait(id)).transpose() {
        Ok(permit) => (permit, engine),
        Err(error) => (None, Err(error)),
    };
    let task = submitted.spawn_on(
        async move {
            let _permit = permit;
            let tag = request["tag"].take();
            let account = request["account"].clone();
            let reply = match engine {
                Ok(engine) => answer(engine, request).await,
                Err(error) => envelope(Err(error)),
            };
            let reply = json!({ "type": "reply", "account": account, "tag": tag, "reply": reply });
            let _ = sender.send(reply);
        },
        bridge.runtime.handle(),
    );
    if let Some((id, server)) = waiting {
        server.waits(id, task);
    }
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
    let Ok(engine) = bridge.engine(&request) else { return -1 };
    let sender = bridge.sender.clone();
    let deliver = move |event| sender.send(event).is_ok();
    bridge.runtime.spawn(async move { engine.follow(request, deliver).await });
    0
}

/// Starts serving HTTP and leaves an envelope with the address. Requests arrive through
/// `vena_next` as `{"type": "http", "id", ...}` and are answered with `vena_respond`.
///
/// # Safety
/// `ptr` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_serve(ptr: *const u8, len: usize) -> i64 {
    // SAFETY: promised by the caller.
    let Some(config) = (unsafe { json_in(ptr, len) }) else {
        return failure("invalid_args", "the configuration is not JSON");
    };
    let Some(bridge) = BRIDGE.get() else { return failure("internal", "not opened") };
    let Some(first) = bridge.engines.first() else { return failure("internal", "no account") };
    let start =
        Server::start(&config, first.folder(), bridge.engines.clone(), bridge.sender.clone());
    match bridge.runtime.block_on(start) {
        Ok((server, about)) => match bridge.server.set(server) {
            Ok(()) => put(&envelope(Ok(about))),
            Err(_) => failure("internal", "serving already"),
        },
        Err(error) => put(&envelope(Err(error))),
    }
}

/// Answers an HTTP request: `{"id", "status", "body"}`, or `{"id", "follow": [requests]}` for a
/// stream of live events.
///
/// # Safety
/// `ptr` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vena_respond(ptr: *const u8, len: usize) -> i32 {
    // SAFETY: promised by the caller.
    let Some(answer) = (unsafe { json_in(ptr, len) }) else { return -1 };
    let Some(server) = BRIDGE.get().and_then(|bridge| bridge.server.get()) else { return -1 };
    // Streams start tasks, which need to know their runtime.
    let _runtime = BRIDGE.get().map(|bridge| bridge.runtime.enter());
    server.told(answer);
    0
}

/// After `vena_close` and the last `vena_respond`: lets the answers go out.
#[unsafe(no_mangle)]
pub extern "C" fn vena_hang_up() {
    if let Some(bridge) = BRIDGE.get()
        && let Some(server) = bridge.server.get()
    {
        bridge.runtime.block_on(server.finish());
    }
}

/// Waits up to `timeout_ms` for a live event: its length, 0 for none, -1 when there are no more.
/// `vena_wake` ends the wait early.
#[unsafe(no_mangle)]
pub extern "C" fn vena_next(timeout_ms: u64) -> i64 {
    let Some(bridge) = BRIDGE.get() else { return -1 };
    let events = bridge.events.lock().unwrap_or_else(|e| e.into_inner());
    next(&events, timeout_ms)
}

fn next(events: &Receiver<Value>, timeout_ms: u64) -> i64 {
    loop {
        return match events.recv_timeout(Duration::from_millis(timeout_ms)) {
            // Whoever does not wait takes what is there, and a wake must not hide what is behind it.
            Ok(Value::Null) if timeout_ms == 0 => continue,
            Ok(Value::Null) => 0,
            Ok(event) => put(&event),
            Err(RecvTimeoutError::Timeout) => 0,
            Err(RecvTimeoutError::Disconnected) => -1,
        };
    }
}

/// Makes the `vena_next` that waits, or else the next one that would, return 0 at once.
#[unsafe(no_mangle)]
pub extern "C" fn vena_wake() {
    if let Some(bridge) = BRIDGE.get() {
        let _ = bridge.sender.send(Value::Null);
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

/// Lets go of the accounts: ends waits, finishes every other call, stops syncing and releases the
/// lock. The outcomes of submitted operations are ready for `vena_next` when it returns.
#[unsafe(no_mangle)]
pub extern "C" fn vena_close() {
    let Some(bridge) = BRIDGE.get() else { return };
    let submitted =
        std::mem::take(&mut *bridge.submitted.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(server) = bridge.server.get() {
        server.close();
    }
    let close = async {
        bridge.engines.iter().for_each(|engine| engine.end_waits());
        submitted.join_all().await;
        join_all(bridge.engines.iter().map(|engine| engine.stop())).await;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| bridge.runtime.block_on(close)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_names_for_one_account_are_refused() {
        let base = std::env::temp_dir().join(format!("vena-ffi-accounts-{}", std::process::id()));
        std::fs::create_dir_all(base.join("a")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("a"), base.join("link")).unwrap();
        let open = |list: &[(&str, &str)]| {
            let list: Vec<Value> = list
                .iter()
                .map(|(name, folder)| json!({ "name": name, "data_dir": base.join(folder) }))
                .collect();
            folders(&json!({ "accounts": list }))
        };
        assert_eq!(open(&[("a", "a"), ("b", "b")]).unwrap().len(), 2);
        #[cfg(unix)]
        assert!(open(&[("a", "a"), ("b", "link")]).is_err());
        assert!(open(&[("a", "a"), ("b", "b/../a")]).is_err());
        assert!(open(&[("a", "a"), ("a", "b")]).is_err());
        assert!(open(&[]).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_wake_ends_a_wait_and_hides_nothing() {
        let (sender, events) = channel();
        sender.send(Value::Null).unwrap();
        assert_eq!(next(&events, 60_000), 0);
        sender.send(Value::Null).unwrap();
        sender.send(json!({ "type": "reply" })).unwrap();
        assert_eq!(next(&events, 0), r#"{"type":"reply"}"#.len() as i64);
        assert_eq!(next(&events, 0), 0);
    }

    #[test]
    fn with_several_accounts_a_request_has_to_name_one() {
        let base = std::env::temp_dir().join(format!("vena-ffi-engines-{}", std::process::id()));
        let config = |names: &[&str]| {
            let list: Vec<Value> =
                names.iter().map(|n| json!({ "name": n, "data_dir": base.join(n) })).collect();
            bridge(&json!({ "accounts": list })).unwrap()
        };
        let one = config(&["work"]);
        assert_eq!(one.engine(&json!({})).unwrap().name(), "work");
        let two = config(&["work", "home"]);
        assert_eq!(two.engine(&json!({ "account": "home" })).unwrap().name(), "home");
        for request in [json!({}), json!({ "account": "other" }), json!({ "account": 1 })] {
            assert_eq!(two.engine(&request).err().unwrap().code, "invalid_args");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
