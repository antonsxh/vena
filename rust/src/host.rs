//! Who owns the stores. The crypto store must have one writer, so the first process to need the
//! account takes a file lock, syncs, and serves the others over a socket in the data folder (a named
//! pipe on Windows).
//! When it exits, the next process to make a call takes over.

use std::{
    fs::File,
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
    sync::{Mutex, Notify, RwLock, broadcast, watch},
    time::{Instant, sleep, timeout},
};

use crate::{
    error::{OpError, envelope},
    ops,
    platform::{self, Listener, Stream},
    session::Session,
};

/// How long a starting or stopping host may take before a call gives up on it.
const TAKEOVER: Duration = Duration::from_secs(20);
/// How long an exiting host lets the calls it is serving finish.
const DRAIN: Duration = Duration::from_secs(30);
/// What the processes of one account say to each other. The hosting one applies the limits of the
/// others, so both have to mean the same by them: this goes up whenever a request, a limit or an
/// event changes its meaning, or one is added that an older host would pass over.
const PROTOCOL: u64 = 1;
/// How long the two may take to agree on it. The answer needs neither the network nor the account.
const GREETING: Duration = Duration::from_secs(10);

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
    There(Stream),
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
        platform::private_dir(&data_dir)?;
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
            if let Ok(stream) = platform::connect(&socket_path(&self.data_dir)).await {
                return Ok(Link::There(stream));
            }
            let mut options = std::fs::OpenOptions::new();
            options.create(true).truncate(false).write(true);
            let lock = platform::private(&mut options).open(self.data_dir.join("host.lock"))?;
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
            let stream = match greet(stream).await {
                Ok(Some(stream)) => stream,
                // It hung up before it heard what this is about, so it is exiting.
                Ok(None) => {
                    sleep(Duration::from_millis(40)).await;
                    continue;
                }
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
        let mut refused = false;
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
                Ok(Link::There(stream)) => {
                    let mut stream = match greet(stream).await {
                        Ok(Some(stream)) => stream,
                        Ok(None) => {
                            sleep(Duration::from_millis(40)).await;
                            continue;
                        }
                        // Said once. Events come as soon as another process hosts the account.
                        Err(error) => {
                            let error = json!({ "type": "sync_error", "error": error.to_json() });
                            if !std::mem::replace(&mut refused, true) && !deliver(error) {
                                return;
                            }
                            sleep(Duration::from_secs(1)).await;
                            continue;
                        }
                    };
                    refused = false;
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

async fn write_line(stream: &mut Stream, value: &Value) -> std::io::Result<()> {
    let mut line = value.to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).await
}

/// Makes sure that the host means the same by a request as we do, before it gets one: an older one
/// would act on it and pass over limits it does not know. Nothing when it hung up. A host from
/// before there was a greeting takes it for an operation, which it does not have.
async fn greet(stream: Stream) -> Result<Option<Stream>, OpError> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    let greeting = async {
        write_line(stream.get_mut(), &json!({ "op": "hello", "protocol": PROTOCOL })).await?;
        stream.read_line(&mut line).await
    };
    let problem = match timeout(GREETING, greeting).await {
        Ok(Ok(1..)) => {
            let answer: Value = serde_json::from_str(&line).unwrap_or_default();
            if answer["protocol"] == PROTOCOL {
                return Ok(Some(stream.into_inner()));
            }
            "is of another version"
        }
        Ok(_) => return Ok(None),
        Err(_) => "does not say its version",
    };
    Err(OpError::new(
        "incompatible_host",
        format!("the vena process that holds this account {problem}, so nothing was asked of it"),
    )
    .hint("quit the other vena processes of this account, such as `vena tui`, `vena mcp` or `vena serve`, and start them again with this version"))
}

async fn ask(mut stream: Stream, request: &Value) -> Option<Value> {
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
    if let Ok(listener) = Listener::bind(&path) {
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

async fn accept(host: Arc<Host>, mut listener: Listener) {
    while let Ok(stream) = listener.accept().await {
        tokio::spawn(serve(host.clone(), stream));
    }
}

async fn read_line(stream: &mut BufReader<Stream>) -> Option<Value> {
    let mut line = String::new();
    let Ok(1..) = stream.read_line(&mut line).await else { return None };
    serde_json::from_str(&line).ok()
}

async fn serve(host: Arc<Host>, stream: Stream) {
    let mut stream = BufReader::new(stream);
    let Some(mut request) = read_line(&mut stream).await else { return };
    let mut serving = None;
    // Older callers begin with their request. They ask for no limit that is not known here.
    if request["op"] == "hello" {
        // Whoever was greeted is served, even if this host is told to exit in between.
        serving = Some(Serving::new(&host));
        let hello = json!({ "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION") });
        if write_line(stream.get_mut(), &hello).await.is_err() {
            return;
        }
        let Ok(Some(next)) = timeout(GREETING, read_line(&mut stream)).await else { return };
        request = next;
    }
    let mut stream = stream.into_inner();
    if request["op"] == "follow" {
        let mut events = host.events.subscribe();
        // Do not keep a stopping host alive: its sender lives as long as we hold it.
        drop((serving, host));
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
    let _serving = serving.unwrap_or_else(|| Serving::new(&host));
    let reply = if request["op"] == "wait" {
        // Nothing follows a request, so what can be read now is the end of it: nobody is waiting.
        tokio::select! {
            reply = ops::run(&host, &request) => envelope(reply),
            _ = platform::hung_up(&mut stream) => return,
        }
    } else {
        envelope(ops::run(&host, &request).await)
    };
    if write_line(&mut stream, &reply).await.is_ok() {
        platform::delivered(stream).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(name: &str) -> Engine {
        let folder = std::env::temp_dir().join(format!("vena-{name}-{}", std::process::id()));
        Engine::new("a".into(), folder).unwrap()
    }

    /// A host that answers every first line with `answer`, and remembers all it was told.
    fn stand_in(folder: &Path, answer: &'static str) -> Arc<std::sync::Mutex<Vec<String>>> {
        let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut listener = Listener::bind(&socket_path(folder)).unwrap();
        let ears = heard.clone();
        tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                let ears = ears.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stream);
                    let mut first = true;
                    let mut line = String::new();
                    while let Ok(1..) = lines.read_line(&mut line).await {
                        ears.lock().unwrap().push(std::mem::take(&mut line));
                        if std::mem::take(&mut first) {
                            lines.get_mut().write_all(answer.as_bytes()).await.unwrap();
                        }
                    }
                });
            }
        });
        heard
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_host_of_another_version_is_told_nothing() {
        for (at, answer) in [
            // What 0.1.0 says to an operation it does not know, logged in or not.
            "{\"ok\":false,\"error\":{\"code\":\"invalid_args\",\"message\":\"unknown operation\"}}\n",
            "{\"ok\":false,\"error\":{\"code\":\"not_logged_in\",\"message\":\"\"}}\n",
            "{\"ok\":true,\"data\":{}}\n",
            "{\"protocol\":2}\n",
            "nonsense\n",
        ]
        .into_iter()
        .enumerate()
        {
            let engine = engine(&format!("old{at}"));
            let heard = stand_in(engine.folder(), answer);
            for op in ["send", "messages", "wait"] {
                let request =
                    json!({ "op": op, "args": { "body": "x" }, "policy": { "verified": true } });
                let reply = engine.call(&request).await;
                assert_eq!(reply["error"]["code"], "incompatible_host", "{answer}: {reply}");
                assert_eq!(reply["error"]["retryable"], false);
                assert!(reply["error"]["hint"].as_str().unwrap().contains("quit"));
            }
            // A stream says so as well, instead of handing on what nobody has sifted.
            let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
            let policy = json!({ "op": "follow", "policy": { "verified": true } });
            let follow = engine.follow(policy, move |event| sender.send(event).is_ok());
            let event = tokio::select! {
                _ = follow => panic!("the stream ended"),
                event = events.recv() => event.unwrap(),
            };
            assert_eq!(event["error"]["code"], "incompatible_host");
            let heard = heard.lock().unwrap().clone();
            assert!(heard.iter().all(|line| line.contains("hello")), "{heard:?}");
            assert!(engine.host.lock().await.is_none(), "it must not open the account itself");
            std::fs::remove_dir_all(engine.folder()).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn processes_of_one_version_share_an_account() {
        let (host, guest) = (engine("same"), engine("same"));
        let status = json!({ "op": "status" });
        assert_eq!(host.call(&status).await["data"]["logged_in"], false);
        assert_eq!(guest.call(&status).await["data"]["logged_in"], false);
        assert!(guest.host.lock().await.is_none());

        // A stream works, and one that asks without a greeting is served as before.
        let events = host.host.lock().await.as_ref().unwrap().events.clone();
        let (sender, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let request = json!({ "op": "follow", "policy": { "verified": true } });
        let follow = guest.follow(request.clone(), move |event| sender.send(event).is_ok());
        let talk = async {
            let mut old = platform::connect(&socket_path(host.folder())).await.unwrap();
            write_line(&mut old, &request).await.unwrap();
            while events.receiver_count() < 2 {
                sleep(Duration::from_millis(5)).await;
            }
            for proven in [false, true] {
                let _ = events.send(Arc::new(json!({ "type": "message", "proven": proven })));
            }
            assert_eq!(heard.recv().await.unwrap()["proven"], true);
            let line = BufReader::new(old).lines().next_line().await.unwrap().unwrap();
            assert!(line.contains("true"));
        };
        tokio::select! {
            _ = follow => panic!("the stream ended"),
            done = timeout(Duration::from_secs(20), talk) => done.unwrap(),
        }
        host.stop().await;
        assert_eq!(guest.call(&status).await["data"]["logged_in"], false);
        assert!(guest.host.lock().await.is_some(), "the next one takes over");
        guest.stop().await;
        std::fs::remove_dir_all(host.folder()).unwrap();
    }
}
