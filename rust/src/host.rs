//! Who owns the stores. The crypto store must have one writer, so the first process to need the
//! account takes a file lock, syncs, and serves the others over a Unix socket in the data folder.
//! When it exits, the next process to make a call takes over.

use std::{
    fs::File,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Notify, RwLock, broadcast, watch},
    time::{Instant, sleep, timeout},
};

use crate::{
    error::{OpError, envelope},
    ops,
    session::Session,
};

/// How long a starting or stopping host may take before a call gives up on it.
const TAKEOVER: Duration = Duration::from_secs(20);
/// How long an exiting host lets the calls it is serving finish.
const DRAIN: Duration = Duration::from_secs(30);

pub struct Host {
    pub data_dir: PathBuf,
    pub session: RwLock<Option<Arc<Session>>>,
    pub events: broadcast::Sender<Arc<Value>>,
    /// Login and logout replace the session, so only one of them runs at a time.
    pub auth: Mutex<()>,
    /// Turns true when this host exits, which ends the calls that only wait.
    pub closing: watch::Sender<bool>,
    active: AtomicUsize,
    idle: Notify,
    acceptor: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    _lock: File,
}

impl Host {
    pub async fn session(&self) -> Result<Arc<Session>, OpError> {
        self.session.read().await.clone().ok_or_else(OpError::not_logged_in)
    }

    async fn stop(&self) {
        self.closing.send_replace(true);
        // Nobody new may arrive once the socket is gone; whoever is being served is finished.
        let _ = std::fs::remove_file(socket_path(&self.data_dir));
        if let Some(acceptor) = self.acceptor.lock().unwrap_or_else(|e| e.into_inner()).take() {
            acceptor.abort();
        }
        let _ = timeout(DRAIN, async {
            loop {
                let idle = self.idle.notified();
                if self.active.load(Ordering::SeqCst) == 0 {
                    break;
                }
                idle.await;
            }
        })
        .await;
        if let Some(session) = self.session.write().await.take() {
            session.stop().await;
        }
    }
}

/// Counts one served call, also when its task is dropped.
struct Serving(Arc<Host>);

impl Serving {
    fn new(host: &Arc<Host>) -> Self {
        host.active.fetch_add(1, Ordering::SeqCst);
        Self(host.clone())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.idle.notify_waiters();
    }
}

fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join("host.sock")
}

enum Link {
    Here(Arc<Host>),
    There(UnixStream),
}

/// This process's view of one account, whether it hosts it or not.
pub struct Engine {
    /// What this process calls the account. Its live events carry it.
    name: String,
    data_dir: PathBuf,
    host: Mutex<Option<Arc<Host>>>,
    closing: watch::Sender<bool>,
}

impl Engine {
    pub fn new(name: String, data_dir: PathBuf) -> Result<Self, OpError> {
        std::fs::create_dir_all(&data_dir)?;
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))?;
        let (host, closing) = (Mutex::new(None), watch::channel(false).0);
        Ok(Self { name, data_dir, host, closing })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn folder(&self) -> &Path {
        &self.data_dir
    }

    async fn link(&self) -> Result<Link, OpError> {
        let deadline = Instant::now() + TAKEOVER;
        let mut host = self.host.lock().await;
        if let Some(host) = host.as_ref() {
            return Ok(Link::Here(host.clone()));
        }
        loop {
            if let Ok(stream) = UnixStream::connect(socket_path(&self.data_dir)).await {
                return Ok(Link::There(stream));
            }
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(self.data_dir.join("host.lock"))?;
            if lock.try_lock().is_ok() {
                let started = start(self.data_dir.clone(), lock).await?;
                *host = Some(started.clone());
                return Ok(Link::Here(started));
            }
            // Someone holds the lock without a socket: it is starting or stopping.
            if Instant::now() > deadline {
                return Err(OpError::new("busy", "another vena process holds this account").hint(
                    "the data folder's path may be too long for a Unix socket (about 90 bytes)",
                ));
            }
            sleep(Duration::from_millis(40)).await;
        }
    }

    /// Runs one operation, here or in the process that hosts the account.
    pub async fn call(&self, request: &Value) -> Value {
        if request["op"] != "wait" {
            return self.dispatch(request).await;
        }
        let mut closing = self.closing.subscribe();
        tokio::select! {
            reply = self.dispatch(request) => reply,
            _ = closing.wait_for(|closing| *closing) => envelope(Err(OpError::closing())),
        }
    }

    async fn dispatch(&self, request: &Value) -> Value {
        let op = request["op"].as_str().unwrap_or_default();
        for _ in 0..4 {
            let stream = match self.link().await {
                Ok(Link::Here(host)) => {
                    let _serving = Serving::new(&host);
                    return envelope(ops::run(&host, request).await);
                }
                Ok(Link::There(stream)) => stream,
                Err(error) => return envelope(Err(error)),
            };
            match ask(stream, request).await {
                // The host is exiting; the next one can answer.
                Some(reply) if reply["error"]["code"] == "busy" && ops::repeatable(op) => continue,
                Some(reply) => return reply,
                None => {}
            }
            // The host went away without an answer. Whether it had acted is unknown.
            if !ops::repeatable(op) {
                let error =
                    OpError::new("uncertain", format!("the hosting process exited during `{op}`"))
                        .hint("check whether it took effect before trying again");
                return envelope(Err(error));
            }
        }
        envelope(Err(OpError::new("busy", "the hosting process keeps exiting")))
    }

    /// Hands live events to `to`, whoever hosts the account, until it takes no more.
    pub async fn follow(&self, request: Value, to: impl Fn(Value) -> bool) {
        let deliver = |mut event: Value| {
            if event.is_object() {
                event["account"] = json!(self.name);
            }
            to(event)
        };
        loop {
            match self.link().await {
                Ok(Link::Here(host)) => {
                    let mut events = host.events.subscribe();
                    loop {
                        let event = match events.recv().await {
                            Ok(event) => event,
                            Err(broadcast::error::RecvError::Lagged(missed)) => {
                                Arc::new(json!({ "type": "gap", "missed": missed }))
                            }
                            Err(broadcast::error::RecvError::Closed) => return,
                        };
                        if ops::visible(&request, &event) && !deliver((*event).clone()) {
                            return;
                        }
                    }
                }
                Ok(Link::There(mut stream)) => {
                    if write_line(&mut stream, &request).await.is_ok() {
                        let mut lines = BufReader::new(stream).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let Ok(event) = serde_json::from_str(&line) else { continue };
                            if !deliver(event) {
                                return;
                            }
                        }
                    }
                    // Events between the two hosts are lost to us, so say so.
                    if !deliver(json!({ "type": "gap" })) {
                        return;
                    }
                }
                Err(_) => sleep(Duration::from_secs(1)).await,
            }
        }
    }

    /// Answers every `wait` of this process now: it would hold up the exit for nothing.
    pub fn end_waits(&self) {
        self.closing.send_replace(true);
    }

    pub async fn stop(&self) {
        self.end_waits();
        if let Some(host) = self.host.lock().await.take() {
            host.stop().await;
        }
    }
}

async fn write_line(stream: &mut UnixStream, value: &Value) -> std::io::Result<()> {
    let mut line = value.to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).await
}

async fn ask(mut stream: UnixStream, request: &Value) -> Option<Value> {
    write_line(&mut stream, request).await.ok()?;
    let line = BufReader::new(stream).lines().next_line().await.ok()??;
    serde_json::from_str(&line).ok()
}

async fn start(data_dir: PathBuf, lock: File) -> Result<Arc<Host>, OpError> {
    let host = Arc::new(Host {
        data_dir: data_dir.clone(),
        session: RwLock::new(None),
        events: broadcast::channel(4096).0,
        auth: Mutex::new(()),
        closing: watch::channel(false).0,
        active: AtomicUsize::new(0),
        idle: Notify::new(),
        acceptor: std::sync::Mutex::new(None),
        _lock: lock,
    });
    // Held until the session is there, so that early callers wait instead of seeing no account.
    let mut session = host.session.write().await;
    let path = socket_path(&data_dir);
    // We hold the lock, so a socket left here belongs to nobody.
    let _ = std::fs::remove_file(&path);
    // A path too long for a socket leaves this process working, only without sharing.
    if let Ok(listener) = UnixListener::bind(&path) {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let task = tokio::spawn(accept(host.clone(), listener));
        *host.acceptor.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }
    let restored = Session::restore(&data_dir, host.events.clone()).await;
    let failed = match restored {
        Ok(restored) => {
            *session = restored;
            None
        }
        Err(error) => Some(error),
    };
    drop(session);
    match failed {
        // The acceptor holds the host, and with it the lock: end both.
        Some(error) => {
            host.stop().await;
            Err(error)
        }
        None => Ok(host),
    }
}

async fn accept(host: Arc<Host>, listener: UnixListener) {
    while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(serve(host.clone(), stream));
    }
}

async fn serve(host: Arc<Host>, stream: UnixStream) {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    let Ok(1..) = stream.read_line(&mut line).await else { return };
    let mut stream = stream.into_inner();
    let Ok(request) = serde_json::from_str::<Value>(&line) else { return };
    if request["op"] == "follow" {
        let mut events = host.events.subscribe();
        // Do not keep a stopping host alive: its sender lives as long as we hold it.
        drop(host);
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    Arc::new(json!({ "type": "gap", "missed": missed }))
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            if ops::visible(&request, &event) && write_line(&mut stream, &event).await.is_err() {
                return;
            }
        }
    }
    let _serving = Serving::new(&host);
    let reply = if request["op"] == "wait" {
        // Nothing follows a request, so what can be read now is the end of it: nobody is waiting.
        tokio::select! {
            reply = ops::run(&host, &request) => envelope(reply),
            _ = stream.readable() => return,
        }
    } else {
        envelope(ops::run(&host, &request).await)
    };
    let _ = write_line(&mut stream, &reply).await;
}
