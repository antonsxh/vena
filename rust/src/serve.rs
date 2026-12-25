//! HTTP for `vena serve`: sockets, limits and who may ask at all. What a request means is decided
//! on the Blood side, by the code that also serves MCP: a request goes there as an event, and the
//! answer comes back by its number. Nothing here waits in a thread, so a slow client or a long
//! `wait` holds up nobody, also on a single processor.

use std::{
    collections::HashMap,
    convert::Infallible,
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_util::stream;
use http_body_util::{
    BodyExt, Full, LengthLimitError, Limited, StreamBody, combinators::UnsyncBoxBody,
};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Body, Bytes, Frame, Incoming},
    header,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time::{Sleep, sleep, timeout},
};

use crate::{
    error::OpError,
    host::Engine,
    session::{random_hex, write_private},
};

/// Arguments are short; files are named by their path and never sent along.
const MAX_BODY: usize = 1024 * 1024;
const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const CONNECTIONS: usize = 512;
/// Requests that only wait and event streams together, so that they leave connections for the rest.
const LONG: usize = 128;
/// How much of a body that is too large is read off, so that its sender gets to see the answer.
const MAX_WASTE: usize = 8 * 1024 * 1024;
const HEAD_TIME: Duration = Duration::from_secs(10);
const BODY_TIME: Duration = Duration::from_secs(30);
/// How long a client may leave us sitting on an answer it does not read.
const WRITE_TIME: Duration = Duration::from_secs(60);
const PING: Duration = Duration::from_secs(15);
/// Events a stream may lag behind before it is cut off. The client comes back and reads what it missed.
const BACKLOG: usize = 1024;
const TOKEN_FILE: &str = "serve.token";
const MIN_TOKEN: usize = 16;

type Content = UnsyncBoxBody<Bytes, Infallible>;
type Reply = Response<Content>;

/// Ends a task when whoever waits for it is gone.
pub struct AbortOnDrop(pub AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct Server {
    token: String,
    /// Names this server answers to, in lower case and without a port.
    hosts: Vec<String>,
    events: std_mpsc::Sender<Value>,
    engines: Vec<Arc<Engine>>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    waits: Mutex<HashMap<u64, AbortHandle>>,
    long: Arc<Semaphore>,
    closing: watch::Sender<bool>,
    open: watch::Sender<usize>,
}

/// The token to ask for: the one given, or the one kept in the account's folder, made the first time.
fn token(folder: &Path, given: Option<&str>) -> Result<(String, Option<PathBuf>), OpError> {
    let fit = |token: &str| token.len() >= MIN_TOKEN && token.bytes().all(|b| b.is_ascii_graphic());
    let bad = |what: String| {
        OpError::invalid(format!(
            "{what} must be at least {MIN_TOKEN} printable characters without spaces"
        ))
    };
    if let Some(given) = given {
        return if fit(given) {
            Ok((given.to_owned(), None))
        } else {
            Err(bad("VENA_SERVE_TOKEN".into()))
        };
    }
    let path = folder.join(TOKEN_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let kept = text.trim();
            if !fit(kept) {
                return Err(bad(format!("the token in {}", path.display())));
            }
            Ok((kept.to_owned(), Some(path)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let made = random_hex()?;
            write_private(&path, format!("{made}\n").as_bytes())?;
            Ok((made, Some(path)))
        }
        Err(e) => Err(e.into()),
    }
}

/// Compares without telling by the time it takes how much was right.
fn same(given: &[u8], wanted: &[u8]) -> bool {
    let mut difference = given.len() ^ wanted.len();
    for (at, byte) in wanted.iter().enumerate() {
        let other = given.get(at).copied().unwrap_or(0);
        difference |= std::hint::black_box(usize::from(byte ^ other));
    }
    std::hint::black_box(difference) == 0
}

/// The name in `name:port`; IPv6 addresses keep their brackets. What is neither is left whole, and
/// so matches no name that is known.
fn host_name(authority: &str) -> &str {
    let end = if authority.starts_with('[') {
        authority.find(']').map_or(authority.len(), |end| end + 1)
    } else {
        authority.find(':').unwrap_or(authority.len())
    };
    let (name, rest) = authority.split_at(end);
    let port = rest.strip_prefix(':').unwrap_or(rest);
    if port.bytes().all(|b| b.is_ascii_digit()) && (rest.is_empty() || rest.starts_with(':')) {
        name
    } else {
        authority
    }
}

/// Whether a request is let in, before anything of it is read but its head.
fn admit(headers: &HeaderMap, hosts: &[String], token: &str) -> Result<(), (StatusCode, OpError)> {
    let one = |name: header::HeaderName| {
        let mut all = headers.get_all(name).iter();
        let first = all.next().and_then(|v| v.to_str().ok());
        if all.next().is_some() { None } else { first }
    };
    // A page on the web can point a name of its own at this computer, but it cannot change what the
    // browser says here.
    let host = one(header::HOST).unwrap_or_default().to_ascii_lowercase();
    if !hosts.iter().any(|known| known == host_name(&host)) {
        return Err((
            StatusCode::MISDIRECTED_REQUEST,
            OpError::new("denied", "this server does not go by that name")
                .hint("`vena serve --host NAME` adds a name"),
        ));
    }
    if headers.contains_key(header::ORIGIN) {
        let origin = one(header::ORIGIN).unwrap_or_default().to_ascii_lowercase();
        let from = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
        if from != Some(host.as_str()) {
            return Err((
                StatusCode::FORBIDDEN,
                OpError::new("denied", "requests from other websites are refused"),
            ));
        }
    }
    let given = one(header::AUTHORIZATION).and_then(|value| {
        let (scheme, token) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
    });
    if !same(given.unwrap_or_default().as_bytes(), token.as_bytes()) {
        return Err((
            StatusCode::UNAUTHORIZED,
            OpError::new("denied", "a valid bearer token is required")
                .hint("send it as `Authorization: Bearer TOKEN`"),
        ));
    }
    Ok(())
}

/// The events of several sources in one queue. It ends for all as soon as one source does, which is
/// what each does when the queue is full: a client that went on with the rest would not notice what
/// it misses. The sources end with the guard, too.
fn merged<F>(
    sources: Vec<impl FnOnce(mpsc::Sender<Value>) -> F>,
) -> (mpsc::Receiver<Value>, AbortOnDrop)
where
    F: Future<Output = ()> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel(BACKLOG);
    let mut tasks = JoinSet::new();
    for source in sources {
        tasks.spawn(source(sender.clone()));
    }
    // Dropping the set ends whoever is left in it, and with the last sender the queue.
    let task = tokio::spawn(async move {
        tasks.join_next().await;
    });
    (receiver, AbortOnDrop(task.abort_handle()))
}

fn body(text: impl Into<Bytes>) -> Content {
    Full::new(text.into()).boxed_unsync()
}

fn answer(status: StatusCode, kind: &str, content: Content) -> Reply {
    let mut reply = Response::new(content);
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    if let Ok(kind) = kind.parse() {
        headers.insert(header::CONTENT_TYPE, kind);
    }
    // Answers hold decrypted messages.
    headers.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    reply
}

/// An answer before the request was read, which ends the connection.
fn refuse(status: StatusCode, error: &OpError) -> Reply {
    let text = json!({ "error": error.to_json() }).to_string();
    let mut reply = answer(status, "application/json", body(text));
    let headers = reply.headers_mut();
    headers.insert(header::CONNECTION, header::HeaderValue::from_static("close"));
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Bearer"));
    }
    reply
}

/// Reads a body off without keeping it, within limits.
async fn waste(body: &mut Incoming) {
    let read = async {
        let mut size = 0;
        while let Some(Ok(frame)) = body.frame().await {
            size += frame.data_ref().map_or(0, Bytes::len);
            if size > MAX_WASTE {
                break;
            }
        }
    };
    let _ = timeout(Duration::from_secs(5), read).await;
}

/// Takes a request off the books when its connection ends, and with it a `wait` nobody waits for.
struct Asked<'a>(&'a Server, u64);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        lock(&self.0.pending).remove(&self.1);
        if let Some(wait) = lock(&self.0.waits).remove(&self.1) {
            wait.abort();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Server {
    /// Starts listening. `config` is `{"listen", "token", "hosts"}`.
    pub async fn start(
        config: &Value,
        folder: &Path,
        engines: Vec<Arc<Engine>>,
        events: std_mpsc::Sender<Value>,
    ) -> Result<(Arc<Self>, Value), OpError> {
        let listen = config["listen"].as_str().unwrap_or_default();
        let address: SocketAddr = listen.parse().map_err(|_| {
            OpError::invalid(format!(
                "`--listen {listen}`: write ADDRESS:PORT, like 127.0.0.1:8420"
            ))
        })?;
        let (token, file) = token(folder, config["token"].as_str().filter(|t| !t.is_empty()))?;
        let listener = TcpListener::bind(address)
            .await
            .map_err(|e| OpError::new("io", format!("cannot listen on {address}: {e}")))?;
        let address = listener.local_addr()?;
        let mut hosts: Vec<String> =
            ["localhost", "127.0.0.1", "[::1]"].map(ToOwned::to_owned).into();
        hosts.push(host_name(&address.to_string()).to_owned());
        let named = config["hosts"].as_array().into_iter().flatten().filter_map(Value::as_str);
        hosts.extend(named.map(|name| host_name(&name.to_ascii_lowercase()).to_owned()));
        let server = Arc::new(Self {
            token,
            hosts,
            events,
            engines,
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            waits: Mutex::default(),
            long: Arc::new(Semaphore::new(LONG)),
            closing: watch::channel(false).0,
            open: watch::channel(0).0,
        });
        tokio::spawn(server.clone().accept(listener));
        let about = json!({
            "address": address.to_string(), "token_file": file, "local": address.ip().is_loopback(),
        });
        Ok((server, about))
    }

    async fn accept(self: Arc<Self>, listener: TcpListener) {
        let slots = Arc::new(Semaphore::new(CONNECTIONS));
        let mut closing = self.closing.subscribe();
        loop {
            // Whoever comes when all are taken waits in the queue of the system.
            let Ok(slot) = slots.clone().acquire_owned().await else { return };
            let stream = tokio::select! {
                stream = listener.accept() => stream,
                _ = closing.wait_for(|closing| *closing) => return,
            };
            match stream {
                Ok((stream, _)) => {
                    tokio::spawn(self.clone().connection(stream, slot));
                }
                // Out of file handles, most likely; they come back.
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    }

    async fn connection(self: Arc<Self>, stream: TcpStream, _slot: OwnedSemaphorePermit) {
        let _ = stream.set_nodelay(true);
        let io = TokioIo::new(Impatient { stream, stuck: None });
        let server = self.clone();
        let service = service_fn(move |request| {
            let server = server.clone();
            async move { Ok::<_, Infallible>(server.respond(request).await) }
        });
        let mut http = hyper::server::conn::http1::Builder::new();
        http.timer(TokioTimer::new())
            .header_read_timeout(HEAD_TIME)
            .max_headers(MAX_HEADERS)
            .max_buf_size(MAX_HEAD);
        let mut connection = std::pin::pin!(http.serve_connection(io, service));
        let mut closing = self.closing.subscribe();
        self.open.send_modify(|open| *open += 1);
        let done = tokio::select! {
            _ = connection.as_mut() => true,
            _ = closing.wait_for(|closing| *closing) => false,
        };
        if !done {
            // What is being answered is finished, and nothing more is read.
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
        self.open.send_modify(|open| *open -= 1);
    }

    async fn respond(&self, request: Request<Incoming>) -> Reply {
        if let Err((status, error)) = admit(request.headers(), &self.hosts, &self.token) {
            return refuse(status, &error);
        }
        let too_large =
            || refuse(StatusCode::PAYLOAD_TOO_LARGE, &OpError::invalid("the body is over 1 MiB"));
        let announced = request.body().size_hint().lower();
        let (head, mut content) = request.into_parts();
        if announced > MAX_BODY as u64 {
            if announced <= MAX_WASTE as u64 {
                waste(&mut content).await;
            }
            return too_large();
        }
        let limited = Limited::new(&mut content, MAX_BODY).collect();
        let content = match timeout(BODY_TIME, limited).await {
            Err(_) => {
                let error = OpError::new("timeout", "the body did not arrive in time");
                return refuse(StatusCode::REQUEST_TIMEOUT, &error);
            }
            Ok(Err(e)) if e.is::<LengthLimitError>() => {
                waste(&mut content).await;
                return too_large();
            }
            Ok(Err(_)) => {
                return refuse(
                    StatusCode::BAD_REQUEST,
                    &OpError::invalid("the body is broken off"),
                );
            }
            Ok(Ok(content)) => content.to_bytes(),
        };
        let Ok(content) = std::str::from_utf8(&content) else {
            return refuse(StatusCode::BAD_REQUEST, &OpError::invalid("the body is not UTF-8"));
        };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(id, sender);
        let _asked = Asked(self, id);
        let text = |name: &str| head.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
        let query: Value = url::form_urlencoded::parse(head.uri.query().unwrap_or("").as_bytes())
            .map(|(key, value)| (key.into_owned(), json!(value)))
            .collect::<serde_json::Map<_, _>>()
            .into();
        let event = json!({
            "type": "http", "id": id, "method": head.method.as_str(), "path": head.uri.path(),
            "query": query, "content_type": text("content-type"),
            "protocol": text("mcp-protocol-version"), "body": content,
        });
        let gone = || {
            let error = OpError::new("busy", "the server is closing");
            refuse(StatusCode::SERVICE_UNAVAILABLE, &error)
        };
        if self.events.send(event).is_err() {
            return gone();
        }
        let Ok(told) = receiver.await else { return gone() };
        if told["follow"].is_array() {
            return self.stream(&told["follow"]);
        }
        let status = told["status"].as_u64().and_then(|s| StatusCode::from_u16(s as u16).ok());
        let status = status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let text = told["body"].as_str().unwrap_or_default().to_owned();
        let head_only = head.method == Method::HEAD;
        let mut reply =
            answer(status, "application/json", body(if head_only { String::new() } else { text }));
        if let Some(allow) = told["allow"].as_str().and_then(|a| a.parse().ok()) {
            reply.headers_mut().insert(header::ALLOW, allow);
        }
        reply
    }

    /// Live events as Server-Sent Events, for the accounts and limits in `follow`.
    fn stream(&self, follow: &Value) -> Reply {
        let Ok(permit) = self.long.clone().try_acquire_owned() else {
            let error = OpError::new("busy", "too many streams and waiting requests are open");
            return refuse(StatusCode::SERVICE_UNAVAILABLE, &error);
        };
        let mut sources = Vec::new();
        for request in follow.as_array().into_iter().flatten() {
            let name = request["account"].as_str();
            let engine = self.engines.iter().find(|e| name.is_none_or(|name| e.name() == name));
            let Some(engine) = engine.cloned() else { continue };
            let request = request.clone();
            sources.push(move |sender: mpsc::Sender<Value>| async move {
                engine
                    .follow(request, |event| {
                        // Verifying and logging in are for the person, here as everywhere else.
                        let private =
                            matches!(event["type"].as_str(), Some("verification" | "login"));
                        private || sender.try_send(event).is_ok()
                    })
                    .await;
            });
        }
        let (receiver, task) = merged(sources);
        let closing = self.closing.subscribe();
        let state = (receiver, closing, task, permit, true);
        let frames =
            stream::unfold(state, |(mut receiver, mut closing, task, permit, first)| async move {
                // Something at once, so that the client sees that it is connected.
                let text = if first {
                    ": connected\n\n".to_owned()
                } else {
                    tokio::select! {
                        next = timeout(PING, receiver.recv()) => match next {
                            Ok(Some(event)) => format!("data: {event}\n\n"),
                            Ok(None) => return None,
                            Err(_) => ": ping\n\n".to_owned(),
                        },
                        _ = closing.wait_for(|closing| *closing) => return None,
                    }
                };
                let frame = Ok::<_, Infallible>(Frame::data(Bytes::from(text)));
                Some((frame, (receiver, closing, task, permit, false)))
            });
        answer(StatusCode::OK, "text/event-stream", StreamBody::new(frames).boxed_unsync())
    }

    /// The answer to request `id` from the Blood side.
    pub fn told(&self, answer: Value) {
        let id = answer["id"].as_u64().unwrap_or(0);
        if let Some(sender) = lock(&self.pending).remove(&id) {
            let _ = sender.send(answer);
        }
    }

    /// Whether a `wait` for request `id` may start. The permit is held while it runs.
    pub fn may_wait(&self, id: u64) -> Result<OwnedSemaphorePermit, OpError> {
        if !lock(&self.pending).contains_key(&id) {
            return Err(OpError::new("busy", "nobody waits for this any more"));
        }
        let permit = self.long.clone().try_acquire_owned();
        permit.map_err(|_| OpError::new("busy", "too many streams and waiting requests are open"))
    }

    /// Remembers the `wait` of request `id`, to end it when its client goes away.
    pub fn waits(&self, id: u64, task: AbortHandle) {
        // Looked at under the same lock that `Asked` takes last, so that neither misses the other.
        let mut waits = lock(&self.waits);
        if lock(&self.pending).contains_key(&id) {
            waits.insert(id, task);
        } else {
            task.abort();
        }
    }

    /// Takes no more connections and ends the event streams.
    pub fn close(&self) {
        self.closing.send_replace(true);
    }

    /// Lets the last answers go out.
    pub async fn finish(&self) {
        let mut open = self.open.subscribe();
        let _ = timeout(Duration::from_secs(3), open.wait_for(|open| *open == 0)).await;
    }
}

/// A connection that gives up on a client that does not read.
struct Impatient {
    stream: TcpStream,
    stuck: Option<Pin<Box<Sleep>>>,
}

impl Impatient {
    fn watch<T>(
        &mut self,
        context: &mut Context<'_>,
        written: Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if written.is_ready() {
            self.stuck = None;
            return written;
        }
        let stuck = self.stuck.get_or_insert_with(|| Box::pin(sleep(WRITE_TIME)));
        match stuck.as_mut().poll(context) {
            Poll::Ready(()) => Poll::Ready(Err(std::io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for Impatient {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for Impatient {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(context, bytes);
        self.watch(context, written)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        let flushed = Pin::new(&mut self.stream).poll_flush(context);
        self.watch(context, flushed)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef";

    fn check(headers: &[(&str, &str)]) -> u16 {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            let name: header::HeaderName = name.parse().unwrap();
            map.append(name, value.parse().unwrap());
        }
        let hosts = ["localhost", "127.0.0.1", "[::1]", "vena"].map(ToOwned::to_owned);
        admit(&map, &hosts, TOKEN).err().map_or(200, |(status, _)| status.as_u16())
    }

    const HOST: (&str, &str) = ("host", "127.0.0.1:8420");
    const GOOD: (&str, &str) = ("authorization", "Bearer 0123456789abcdef");

    #[test]
    fn nobody_gets_in_without_the_token() {
        assert_eq!(check(&[HOST, GOOD]), 200);
        assert_eq!(check(&[HOST, ("authorization", "bearer  0123456789abcdef")]), 200);
        assert_eq!(check(&[HOST]), 401);
        for bad in [
            "Bearer 0123456789abcdeX",
            "Bearer 0123456789abcde",
            "Bearer 0123456789abcdef0",
            "Bearer ",
            "Basic 0123456789abcdef",
            "0123456789abcdef",
        ] {
            assert_eq!(check(&[HOST, ("authorization", bad)]), 401, "{bad}");
        }
        // Said twice, it is not clear which one counts.
        assert_eq!(check(&[HOST, GOOD, GOOD]), 401);
    }

    #[test]
    fn a_name_that_was_pointed_here_is_refused() {
        for host in ["localhost", "LOCALHOST:8420", "[::1]:8420", "vena:80"] {
            assert_eq!(check(&[("host", host), GOOD]), 200, "{host}");
        }
        for host in
            ["evil.example", "evil.example:8420", "127.0.0.1.evil.example", "", "[::1].evil"]
        {
            assert_eq!(check(&[("host", host), GOOD]), 421, "{host}");
        }
        assert_eq!(check(&[GOOD]), 421);
        assert_eq!(check(&[HOST, ("host", "evil.example"), GOOD]), 421);
    }

    #[test]
    fn other_websites_are_refused() {
        assert_eq!(check(&[HOST, GOOD, ("origin", "http://127.0.0.1:8420")]), 200);
        assert_eq!(check(&[("host", "vena"), GOOD, ("origin", "https://vena")]), 200);
        for origin in ["https://evil.example", "null", "http://127.0.0.1:9999", "file://"] {
            assert_eq!(check(&[HOST, GOOD, ("origin", origin)]), 403, "{origin}");
        }
    }

    #[tokio::test]
    async fn one_account_that_overflows_ends_the_stream_of_all() {
        type Source = Pin<Box<dyn Future<Output = ()> + Send>>;
        type Begin = Box<dyn FnOnce(mpsc::Sender<Value>) -> Source>;
        let gone = Arc::new(());
        let quiet = |held: Arc<()>| -> Begin {
            Box::new(move |sender| {
                Box::pin(async move {
                    let _held = (held, sender);
                    std::future::pending().await
                })
            })
        };
        let busy: Begin = Box::new(|sender| {
            Box::pin(async move { while sender.try_send(json!({ "account": "busy" })).is_ok() {} })
        });
        let soon = Duration::from_secs(10);
        let (mut receiver, _task) = merged(vec![quiet(gone.clone()), busy, quiet(gone.clone())]);
        // What fitted in still arrives, and then nothing more, also not from the quiet accounts.
        let mut count = 0;
        while timeout(soon, receiver.recv()).await.expect("the stream stays open").is_some() {
            count += 1;
        }
        assert_eq!(count, BACKLOG);
        assert_eq!(Arc::strong_count(&gone), 1, "a source is still running");

        // A client that leaves ends them as well.
        let (mut receiver, task) = merged(vec![quiet(gone.clone()), quiet(gone.clone())]);
        assert!(timeout(Duration::from_millis(50), receiver.recv()).await.is_err());
        drop(task);
        assert!(timeout(soon, receiver.recv()).await.unwrap().is_none());
        assert_eq!(Arc::strong_count(&gone), 1);
    }

    #[test]
    fn a_token_is_made_once_and_kept_private() {
        let folder = std::env::temp_dir().join(format!("vena-ffi-token-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (made, path) = token(&folder, None).unwrap();
        let path = path.unwrap();
        assert_eq!(made.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(token(&folder, None).unwrap().0, made);
        assert_eq!(token(&folder, Some(TOKEN)).unwrap(), (TOKEN.to_owned(), None));
        for weak in ["short", "with spaces in it 123"] {
            assert!(token(&folder, Some(weak)).is_err());
        }
        std::fs::write(&path, "\n").unwrap();
        assert!(token(&folder, None).is_err(), "an emptied file must not open the door");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
