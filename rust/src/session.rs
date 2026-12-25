//! One logged-in account: its client, its stores and the loop that keeps them in sync.

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use futures_util::StreamExt;
use matrix_sdk::{
    AuthSession, Client, Room, RoomState, SqliteCryptoStore, SqliteEventCacheStore,
    SqliteMediaStore, SqliteStateStore, SqliteStoreConfig,
    authentication::{
        matrix::MatrixSession,
        oauth::{
            ClientRegistrationData, OAuthSession,
            registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType},
        },
    },
    config::{RequestConfig, StoreConfig, SyncSettings},
    cross_process_lock::CrossProcessLockConfig,
    deserialized_responses::TimelineEvent,
    encryption::{BackupDownloadStrategy, EncryptionSettings, backups::BackupState},
    reqwest,
    ruma::{
        api::client::{
            discovery::get_authorization_server_metadata::v1::{
                AuthorizationServerMetadata, GrantType,
            },
            filter::FilterDefinition,
            sync::sync_events::{msc4186::request::Typing, v3::Filter},
        },
        events::StateEventType,
        push::Action,
        serde::Raw,
    },
    sliding_sync::{
        PollTimeout, SlidingSync, SlidingSyncList, SlidingSyncListLoadingState, SlidingSyncMode,
        Version, VersionBuilder,
    },
    store::RoomLoadSettings,
    sync::RoomUpdates,
    utils::local_server::LocalServerBuilder,
};
use matrix_sdk_base::crypto::CollectStrategy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, broadcast, watch},
    time::{sleep, timeout},
};

use crate::{
    ahead::Ahead,
    error::{OpError, chain},
    opened::Reader,
    packs::ROOM_PACKS,
    platform, timeline, trust,
    verify::Flows,
};

/// The first sync of a large account is slow; later ones answer at once.
const FIRST_SYNC: Duration = Duration::from_secs(300);
const IN_BROWSER: Duration = Duration::from_secs(900);
const LONG_POLL: Duration = Duration::from_secs(30);
/// How many connections each database may have. The SDK looks up the key of every message of a page
/// at once, and with its default of four for each processor every lookup opened a new connection,
/// which costs far more than waiting for one that is open.
const CONNECTIONS: usize = 4;
/// How long the server has to answer a request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// The file in a store folder whose age says when its databases were optimised last.
const OPTIMIZED: &str = "optimized";
const OPTIMIZE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How many rooms a new device asks for with each round of the room list.
const ROOMS_A_ROUND: u32 = 50;

/// What is kept between runs, in `session.json`, readable by the user only.
#[derive(Serialize, Deserialize, Clone)]
struct Saved {
    homeserver: String,
    store: String,
    /// The key of the databases, as hex.
    store_key: String,
    /// Whether the server offered sliding sync at login. The stores remember where a sync stopped,
    /// so an account keeps to the kind it began with.
    #[serde(default)]
    sliding: bool,
    /// Whether room keys also go to devices their owner has not signed: the person's own choice.
    #[serde(default)]
    share_with_all: bool,
    /// One of the two, by how the account logged in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<MatrixSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oauth: Option<OAuthSession>,
}

impl Saved {
    fn read(data_dir: &Path) -> Result<Option<Self>, OpError> {
        match std::fs::read_to_string(session_file(data_dir)) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| OpError::new("internal", format!("session.json is damaged: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn with_session_of(mut self, client: &Client) -> Self {
        (self.session, self.oauth) = match client.session() {
            Some(AuthSession::Matrix(session)) => (Some(session), None),
            Some(AuthSession::OAuth(session)) => (None, Some(*session)),
            _ => (None, None),
        };
        self
    }

    fn write(&self, data_dir: &Path) -> Result<(), OpError> {
        let text =
            serde_json::to_vec_pretty(self).map_err(|e| OpError::new("internal", e.to_string()))?;
        Ok(write_private(&session_file(data_dir), &text)?)
    }
}

#[derive(Clone)]
enum Sync {
    Starting,
    Ready,
    Failed(OpError),
}

pub struct Session {
    pub client: Client,
    pub me: String,
    pub share_with_all: bool,
    pub flows: Flows,
    pub reader: Arc<Reader>,
    /// The page of the room that is likely to be opened next.
    pub ahead: Arc<Ahead>,
    activity: Activity,
    sync: watch::Receiver<Sync>,
    /// Ends the wait of the sync, see `Source::next`.
    hurry: Arc<Notify>,
    /// Turns true when the news of the first sync has been told, which is after `Sync::Ready`.
    told: watch::Receiver<bool>,
    /// Turns true when the SDK has prepared the encryption.
    set_up: watch::Receiver<bool>,
    /// Held by the sync from the first news it passes on in a round until that round ends.
    unfinished: Arc<AsyncMutex<()>>,
    /// The sync, until it is stopped.
    task: AsyncMutex<Option<tokio::task::JoinHandle<()>>>,
}

/// When something was last said in each room. The SDK knows it only with sliding sync.
#[derive(Clone, Default)]
struct Activity(Arc<Mutex<HashMap<String, u64>>>);

const ACTIVITY: &[u8] = b"vena.activity";

impl Activity {
    async fn load(&self, client: &Client) {
        if let Ok(Some(bytes)) = client.state_store().get_custom_value(ACTIVITY).await
            && let Ok(known) = serde_json::from_slice(&bytes)
        {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = known;
        }
    }

    async fn note(&self, client: &Client, rooms: &RoomUpdates) {
        let bytes = {
            let mut known = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            for (room_id, update) in &rooms.joined {
                let newest = update.timeline.events.iter().filter_map(|event| {
                    let raw = event.raw().deserialize_as_unchecked::<Value>().ok()?;
                    let said =
                        matches!(timeline::classify(&raw, ""), Some(timeline::Item::Message(_)));
                    raw["origin_server_ts"].as_u64().filter(|_| said)
                });
                if let Some(newest) = newest.max() {
                    let last = known.entry(room_id.to_string()).or_default();
                    changed |= newest > *last;
                    *last = newest.max(*last);
                }
            }
            if !changed {
                return;
            }
            serde_json::to_vec(&*known).unwrap_or_default()
        };
        let _ = client.state_store().set_custom_value_no_read(ACTIVITY, bytes).await;
    }
}

pub enum Credentials {
    Password {
        user: String,
        password: String,
    },
    Token(String),
    Sso,
    /// Shows a code to confirm in a browser on any device, or uses one on this computer.
    OAuth {
        browser: bool,
    },
}

/// 32 random bytes as hex.
pub fn random_hex() -> Result<String, OpError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| OpError::new("internal", format!("no random numbers: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    let mut bytes = [0u8; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (at, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// Writes a private file whole or not at all.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut options = std::fs::OpenOptions::new();
    let mut file = platform::private(options.write(true).create_new(true)).open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    // Windows renames no file that is open.
    drop(file);
    std::fs::rename(temporary, path)
}

/// Whether the databases are due for `PRAGMA optimize`, by when they had it last. A time that is
/// not known, or still to come, says nothing.
fn optimize_due(last: Option<SystemTime>, now: SystemTime) -> bool {
    last.and_then(|last| now.duration_since(last).ok()).is_none_or(|age| age >= OPTIMIZE_EVERY)
}

/// The databases, opened as the SDK's builder would. They are opened here because the SDK would
/// optimise them every time, which is a waste for a process that lives a fraction of a second. The
/// one for the encryption is returned beside them, for the `Reader`.
async fn open_stores(
    path: &Path,
    key: &[u8; 32],
) -> Result<(StoreConfig, SqliteCryptoStore), OpError> {
    let marker = path.join(OPTIMIZED);
    let last = std::fs::metadata(&marker).and_then(|marker| marker.modified()).ok();
    let optimize = optimize_due(last, SystemTime::now());
    let config =
        SqliteStoreConfig::new(path).key(Some(key)).pool_max_size(CONNECTIONS).optimize(optimize);
    let (state, event_cache, media, crypto) = tokio::try_join!(
        SqliteStateStore::open_with_config(&config),
        SqliteEventCacheStore::open_with_config(&config),
        SqliteMediaStore::open_with_config(&config),
        SqliteCryptoStore::open_with_config(&config),
    )
    .map_err(|e| OpError::new("internal", format!("cannot open the databases: {}", chain(&e))))?;
    if optimize {
        // Writing is what gives the file a new time. Without it the next opening optimises again.
        let _ = std::fs::write(marker, b"\n");
    }
    let config = StoreConfig::new(CrossProcessLockConfig::SingleProcess)
        .state_store(state)
        .event_cache_store(event_cache)
        .media_store(media)
        .crypto_store(crypto.clone());
    Ok((config, crypto))
}

/// The HTTP client as the SDK would make it. Making it reads all certificates of the system, which
/// takes a while, so `build` does that beside opening the stores and not after.
fn http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("vena/", env!("CARGO_PKG_VERSION")))
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .http2_keep_alive_interval(Duration::from_secs(10))
        .http2_keep_alive_timeout(Duration::from_secs(5))
        .http2_keep_alive_while_idle(true)
        .timeout(REQUEST_TIMEOUT)
        .build()
}

async fn build(
    homeserver: &str,
    store: &Path,
    store_key: &str,
    sync: VersionBuilder,
    share_with_all: bool,
) -> Result<(Client, SqliteCryptoStore), OpError> {
    // A key and not a passphrase: stretching one took over a second in every process.
    let key = from_hex(store_key)
        .ok_or_else(|| OpError::new("internal", "the database key in session.json is damaged"))?;
    let unreachable = |e: &dyn std::error::Error| {
        OpError::new("network", format!("cannot reach {homeserver}: {}", chain(e)))
    };
    let http = tokio::task::spawn_blocking(http_client);
    let (stores, keys) = open_stores(store, &key).await?;
    let http = http.await.map_err(|e| OpError::new("internal", e.to_string()))?;
    let http = http.map_err(|e| unreachable(&e))?;
    let builder = Client::builder();
    // A URL is taken as it is; a bare server name goes through .well-known discovery.
    let builder = if homeserver.contains("://") {
        builder.homeserver_url(homeserver)
    } else {
        builder.server_name_or_homeserver_url(homeserver)
    };
    let client = builder
        .store_config(stores)
        // The lock of `Host` keeps other processes out. The SDK would guard against them as well, by
        // writing to the database, and waiting for the disk, at every use of what it caches.
        .cross_process_store_config(CrossProcessLockConfig::SingleProcess)
        .http_client(http)
        .request_config(RequestConfig::new().timeout(REQUEST_TIMEOUT).retry_limit(3))
        .sliding_sync_version_builder(sync)
        .handle_refresh_tokens()
        .with_room_key_recipient_strategy(if share_with_all {
            CollectStrategy::AllDevices
        } else {
            CollectStrategy::IdentityBasedStrategy
        })
        .with_encryption_settings(EncryptionSettings {
            auto_enable_cross_signing: true,
            backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
            auto_enable_backups: false,
        })
        .build()
        .await
        .map_err(|e| unreachable(&e))?;
    Ok((client, keys))
}

fn session_file(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

/// Removes the stores of logins that failed or ended: their keys are gone. Only the host may do
/// this, before anybody logs in.
fn remove_other_stores(data_dir: &Path, current: Option<&str>) {
    for entry in std::fs::read_dir(data_dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| n.starts_with("store-") && Some(n) != current) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

impl Session {
    /// The saved account, or `None` when nobody is logged in.
    pub async fn restore(
        data_dir: &Path,
        events: broadcast::Sender<Arc<Value>>,
    ) -> Result<Option<Arc<Self>>, OpError> {
        let saved = Saved::read(data_dir)?;
        remove_other_stores(data_dir, saved.as_ref().map(|s| s.store.as_str()));
        let Some(saved) = saved else { return Ok(None) };
        let sync = if saved.sliding { VersionBuilder::Unstable } else { VersionBuilder::None };
        let store = data_dir.join(&saved.store);
        let (client, keys) =
            build(&saved.homeserver, &store, &saved.store_key, sync, saved.share_with_all).await?;
        keep_tokens(&client, data_dir)?;
        if let Some(session) = saved.oauth {
            client.oauth().restore_session(session, RoomLoadSettings::default()).await?;
        } else if let Some(session) = saved.session {
            client.matrix_auth().restore_session(session, RoomLoadSettings::default()).await?;
        } else {
            return Err(OpError::new("internal", "session.json holds no session"));
        }
        Ok(Some(Self::run(client, keys, saved.share_with_all, events).await))
    }

    pub async fn login(
        data_dir: &Path,
        homeserver: &str,
        credentials: Credentials,
        device_name: &str,
        classic: bool,
        events: broadcast::Sender<Arc<Value>>,
    ) -> Result<Arc<Self>, OpError> {
        let store_key = random_hex()?;
        // Every login is a new device, and a device needs a crypto store of its own.
        let store = format!("store-{}", &random_hex()?[..12]);
        let folder = data_dir.join(&store);
        let result = async {
            let discover = if classic { VersionBuilder::None } else { VersionBuilder::Discover };
            let (client, keys) = match build(homeserver, &folder, &store_key, discover, false).await
            {
                Ok(built) => built,
                // Not every server has it, and the classic sync works everywhere.
                Err(_) => {
                    build(homeserver, &folder, &store_key, VersionBuilder::None, false).await?
                }
            };
            let auth = client.matrix_auth();
            if matches!(credentials, Credentials::Password { .. }) {
                needs_password_login(&client).await?;
            }
            match &credentials {
                Credentials::Password { user, password } => {
                    auth.login_username(user, password)
                        .initial_device_display_name(device_name)
                        .await?;
                }
                Credentials::Token(token) => {
                    auth.login_token(token).initial_device_display_name(device_name).await?;
                }
                Credentials::Sso => {
                    let events = events.clone();
                    let login = auth
                        .login_sso(|url| async move {
                            let step = json!({ "type": "login", "kind": "sso", "url": url });
                            let _ = events.send(Arc::new(step));
                            Ok(())
                        })
                        .initial_device_display_name(device_name);
                    in_browser(login.into_future()).await??;
                }
                Credentials::OAuth { browser } => oauth_login(&client, *browser, &events).await?,
            }
            let saved = Saved {
                homeserver: client.homeserver().to_string(),
                store: store.clone(),
                store_key: store_key.clone(),
                sliding: !matches!(client.sliding_sync_version(), Version::None),
                share_with_all: false,
                session: None,
                oauth: None,
            };
            let saved = saved.with_session_of(&client);
            if saved.session.is_none() && saved.oauth.is_none() {
                return Err(OpError::new("internal", "login left no session"));
            }
            saved.write(data_dir)?;
            keep_tokens(&client, data_dir)?;
            Ok((client, keys))
        }
        .await;
        match result {
            Ok((client, keys)) => Ok(Self::run(client, keys, false, events).await),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&folder);
                Err(error)
            }
        }
    }

    /// Ends the session on the server, unless `local`, and removes what is stored here.
    pub async fn logout(&self, data_dir: &Path, local: bool) -> Result<(), OpError> {
        if !local {
            self.client.logout().await?;
        }
        self.stop().await;
        let saved = Saved::read(data_dir);
        std::fs::remove_file(session_file(data_dir))?;
        if let Ok(Some(saved)) = saved
            && saved.store.starts_with("store-")
            && !saved.store.contains(['/', '.'])
        {
            let removed = std::fs::remove_dir_all(data_dir.join(saved.store));
            // Windows removes no file that is open, and the databases are until the client is gone.
            // Without its key the store is unreadable, and the next host removes it.
            if cfg!(not(windows)) {
                removed?;
            }
        }
        Ok(())
    }

    /// Writes down who gets room keys. It takes effect when the account is opened again.
    pub fn choose_sharing(data_dir: &Path, with_all: bool) -> Result<(), OpError> {
        let mut saved = Saved::read(data_dir)?.ok_or_else(OpError::not_logged_in)?;
        saved.share_with_all = with_all;
        saved.write(data_dir)
    }

    async fn run(
        client: Client,
        keys: SqliteCryptoStore,
        share_with_all: bool,
        events: broadcast::Sender<Arc<Value>>,
    ) -> Arc<Self> {
        let (state, sync) = watch::channel(Sync::Starting);
        let me = client.user_id().map(ToString::to_string).unwrap_or_default();
        let activity = Activity::default();
        // Before the sync starts: the order of the rooms is needed while it runs.
        activity.load(&client).await;
        let flows = Flows::new(&client, events.clone());
        let reader = Arc::new(Reader::new(keys));
        let ahead = Arc::new(Ahead::default());
        let hurry = Arc::new(Notify::new());
        // Only one caller can wait for the SDK itself, so this one does and tells all others.
        let (prepared, set_up) = watch::channel(false);
        let (telling, told) = watch::channel(false);
        let waiting = client.clone();
        tokio::spawn(async move {
            waiting.encryption().wait_for_e2ee_initialization_tasks().await;
            prepared.send_replace(true);
        });
        let unfinished = Arc::new(AsyncMutex::new(()));
        let relay = Relay {
            me: me.clone(),
            events,
            activity: activity.clone(),
            ahead: ahead.clone(),
            announced: HashSet::new(),
            unfinished: unfinished.clone(),
        };
        let task = tokio::spawn(keep_synced(
            client.clone(),
            relay,
            state,
            telling,
            hurry.clone(),
            set_up.clone(),
        ));
        let task = AsyncMutex::new(Some(task));
        Arc::new(Self {
            client,
            me,
            share_with_all,
            flows,
            reader,
            ahead,
            activity,
            sync,
            hurry,
            told,
            set_up,
            unfinished,
            task,
        })
    }

    /// When the last message was sent in a room, in ms since 1970; 0 when not known.
    pub fn last_active(&self, room_id: &str) -> u64 {
        let known = self.activity.0.lock().unwrap_or_else(|e| e.into_inner());
        known.get(room_id).copied().unwrap_or(0)
    }

    /// Waits until the state reflects the server. A failing first sync is reported, not waited out.
    pub async fn ready(&self) -> Result<(), OpError> {
        first_sync(self.sync.clone()).await
    }

    /// Asks for the latest page of `room` before anyone opens it, see `Ahead`.
    pub fn prefetch(&self, room: Room, limit: u64) {
        let ready = first_sync(self.sync.clone());
        self.ahead.start(room, limit, self.reader.clone(), ready);
    }

    /// Waits until the SDK has prepared the encryption, which can take longer than `ready`. What it
    /// knows of the recovery key is only right after this.
    pub async fn set_up(&self) {
        // Without a sender nothing is being prepared any more.
        let _ = self.set_up.clone().wait_for(|done| *done).await;
    }

    /// Waits until the news that the first sync brought has been told. Whoever listens from then on
    /// hears only of what came later.
    pub async fn told(&self) {
        // Without a sender the sync has ended, and tells nothing any more.
        let _ = self.told.clone().wait_for(|done| *done).await;
    }

    /// Whether `ready` has nothing left to wait for.
    pub fn is_ready(&self) -> bool {
        matches!(*self.sync.borrow(), Sync::Ready)
    }

    /// To be called before something is sent to `room`. The first message into an encrypted room
    /// waits until the devices of its members are known. The SDK asks for them, but for a member
    /// without any it goes on waiting for a question that only the next round of the sync sends,
    /// and gives up after five seconds. So the sync starts its next round now.
    pub async fn before_sending(&self, room: &Room) {
        let first = room.state() == RoomState::Joined && !room.are_members_synced();
        if first && room.encryption_state().is_encrypted() {
            // What goes wrong here goes wrong again when sending, which reports it.
            let _ = room.sync_members().await;
            self.hurry.notify_one();
        }
    }

    pub fn is_synced(&self) -> bool {
        matches!(*self.sync.borrow(), Sync::Ready)
    }

    pub async fn stop(&self) {
        // Held to the end, so that a second call does not return before the first is done.
        let mut task = self.task.lock().await;
        // Aborted and not waited for: nobody is going to read its page.
        self.ahead.close();
        // What was passed on in this round must not come again in the next process, which it would
        // if the sync did not get to write down how far it is.
        let _whole = timeout(Duration::from_secs(1), self.unfinished.lock()).await;
        let _ = timeout(Duration::from_secs(1), async {
            if let Some(task) = task.take() {
                task.abort();
                // Let the aborted sync let go of the stores.
                let _ = task.await;
            }
            // The SDK's preparations cannot be aborted, and hold the stores until they end.
            self.set_up().await;
        })
        .await;
    }
}

async fn first_sync(mut sync: watch::Receiver<Sync>) -> Result<(), OpError> {
    let state = timeout(FIRST_SYNC, sync.wait_for(|s| !matches!(s, Sync::Starting))).await;
    match state {
        Ok(Ok(state)) => match &*state {
            Sync::Failed(error) => Err(error.clone()),
            _ => Ok(()),
        },
        Ok(Err(_)) => Err(OpError::closing()),
        Err(_) => Err(OpError::new("timeout", "the first sync has not finished yet")),
    }
}

/// Says what to do instead where the server takes no passwords.
async fn needs_password_login(client: &Client) -> Result<(), OpError> {
    let types = match client.matrix_auth().get_login_types().await.map_err(OpError::from) {
        Ok(answer) => answer.flows,
        // Gone altogether, on a server that leaves accounts to another service.
        Err(error) if error.code == "not_found" => Vec::new(),
        Err(error) => return Err(error),
    };
    if types.iter().any(|flow| flow.login_type() == "m.login.password") {
        return Ok(());
    }
    let error = OpError::new("invalid_args", "this server takes no passwords from other programs");
    let sso = types.iter().any(|flow| flow.login_type() == "m.login.sso");
    Err(if client.oauth().server_metadata().await.is_ok() {
        error.hint("log in with `--oauth`, and confirm in a browser")
    } else if sso {
        error.hint("log in with `--sso`, through a browser on this computer")
    } else {
        error
    })
}

/// Whether the accounts of this server can be confirmed on any device with a code.
fn has_device_codes(metadata: &AuthorizationServerMetadata) -> bool {
    metadata.device_authorization_endpoint.is_some()
        && metadata.grant_types_supported.contains(&GrantType::DeviceCode)
}

fn not_completed(e: &dyn std::error::Error) -> OpError {
    OpError::new("forbidden", format!("the login was not completed: {}", chain(e)))
}

fn registration(grant: OAuthGrantType) -> Result<ClientRegistrationData, OpError> {
    let home = "https://github.com/antonsxh/vena".parse();
    let home = home.map_err(|_| OpError::new("internal", "the client address is no URL"))?;
    let mut metadata =
        ClientMetadata::new(ApplicationType::Native, vec![grant], Localized::new(home, []));
    metadata.client_name = Some(Localized::new("Vena".to_owned(), []));
    let metadata = Raw::new(&metadata).map_err(|e| OpError::new("internal", e.to_string()))?;
    Ok(ClientRegistrationData::new(metadata))
}

/// With a code where the server has them, because that works from any device. Otherwise, or if
/// `browser` says so, through a browser on this computer.
async fn oauth_login(
    client: &Client,
    browser: bool,
    events: &broadcast::Sender<Arc<Value>>,
) -> Result<(), OpError> {
    let metadata = client.oauth().server_metadata().await.map_err(|e| {
        OpError::new("invalid_args", format!("this server has no OAuth: {}", chain(&e)))
            .hint("`--sso` may work, or a password")
    })?;
    if browser || !has_device_codes(&metadata) {
        return redirect_login(client, events).await;
    }
    let registration = registration(OAuthGrantType::DeviceCode)?;
    let login = client.oauth().login_with_device_code(None, Some(registration), None).await;
    let login = login.map_err(|e| {
        not_completed(&e).hint("`--oauth --browser` logs in through a browser on this computer")
    })?;
    // The complete address carries the code already.
    let url = login.verification_uri_complete().unwrap_or(login.verification_uri());
    let step = json!({
        "type": "login", "kind": "oauth", "url": url, "code": login.user_code(),
        "qr": crate::verify::modules(url.as_str().as_bytes()),
    });
    let _ = events.send(Arc::new(step));
    login.finish().await.map_err(|e| not_completed(&e))
}

/// The browser comes back to a port of ours with a code, which only this login can use.
async fn redirect_login(
    client: &Client,
    events: &broadcast::Sender<Arc<Value>>,
) -> Result<(), OpError> {
    let oauth = client.oauth();
    let (address, answer) = LocalServerBuilder::new().spawn().await?;
    let grant = OAuthGrantType::AuthorizationCode { redirect_uris: vec![address.clone()] };
    let login = oauth.login(address, None, Some(registration(grant)?), None).build().await;
    let login = login.map_err(|e| not_completed(&e))?;
    let _ = events
        .send(Arc::new(json!({ "type": "login", "kind": "browser", "url": login.url.as_str() })));
    let query = in_browser(answer.into_future()).await?;
    let query = query.ok_or_else(|| {
        OpError::new("forbidden", "the browser came back without an answer from the server")
    })?;
    oauth.finish_login(query.into()).await.map_err(|e| not_completed(&e))
}

/// Waits for a person at a browser, but not for one who gave up: nobody else could log in then.
async fn in_browser<T>(answer: impl Future<Output = T>) -> Result<T, OpError> {
    timeout(IN_BROWSER, answer)
        .await
        .map_err(|_| OpError::new("timeout", "nobody finished the login in the browser"))
}

/// Writes renewed tokens down before they are used: the server forgets the old ones, so a crash in
/// between would end the login.
fn keep_tokens(client: &Client, data_dir: &Path) -> Result<(), OpError> {
    let (load, save) = (data_dir.to_owned(), data_dir.to_owned());
    client.set_session_callbacks(
        Box::new(move |_| {
            let saved = Saved::read(&load).map_err(|e| e.message)?.ok_or("logged out")?;
            let tokens = saved.oauth.map(|s| s.user.tokens).or(saved.session.map(|s| s.tokens));
            Ok(tokens.ok_or("no session")?)
        }),
        Box::new(move |client| {
            let saved = Saved::read(&save).map_err(|e| e.message)?.ok_or("logged out")?;
            Ok(saved.with_session_of(&client).write(&save).map_err(|e| e.message)?)
        }),
    )?;
    Ok(())
}

/// Where the updates come from.
enum Source {
    Classic,
    Sliding {
        sync: Box<SlidingSync>,
        updates: broadcast::Receiver<RoomUpdates>,
        all: SlidingSyncList,
    },
}

/// What a room has to bring along for the operations to work without asking again.
const STATE: &[(StateEventType, &str)] = &[
    (StateEventType::RoomCreate, ""),
    (StateEventType::RoomName, ""),
    (StateEventType::RoomTopic, ""),
    (StateEventType::RoomAvatar, ""),
    (StateEventType::RoomCanonicalAlias, ""),
    (StateEventType::RoomEncryption, ""),
    (StateEventType::RoomHistoryVisibility, ""),
    (StateEventType::RoomJoinRules, ""),
    (StateEventType::RoomPinnedEvents, ""),
    (StateEventType::RoomPowerLevels, ""),
    (StateEventType::RoomTombstone, ""),
    (StateEventType::MemberHints, ""),
    (StateEventType::SpaceChild, "*"),
    (StateEventType::RoomMember, "$LAZY"),
    (StateEventType::RoomMember, "$ME"),
];

fn no_typing() -> Typing {
    let mut typing = Typing::default();
    typing.enabled = Some(false);
    typing
}

/// How many rooms each round of the room list adds. A device that has synced before asks for all
/// it knows at once: the server remembers what it sent and answers with what changed, so more
/// rounds would only be more waiting. The extra ones are for rooms joined since.
fn batch_size(synced_before: bool, known_rooms: usize) -> u32 {
    if !synced_before {
        return ROOMS_A_ROUND;
    }
    u32::try_from(known_rooms).unwrap_or(u32::MAX).saturating_add(ROOMS_A_ROUND)
}

impl Source {
    async fn new(client: &Client, synced_before: bool) -> Result<Self, OpError> {
        if matches!(client.sliding_sync_version(), Version::None) {
            return Ok(Self::Classic);
        }
        let state = STATE.iter().map(|(kind, key)| (kind.clone(), (*key).to_owned()));
        let packs = ROOM_PACKS.map(|kind| (StateEventType::from(kind), "*".to_owned()));
        let list = SlidingSyncList::builder("all")
            .sync_mode(SlidingSyncMode::new_growing(batch_size(
                synced_before,
                client.rooms().len(),
            )))
            .timeline_limit(20)
            .required_state(state.chain(packs).collect())
            // A new process has not loaded the list yet, and the SDK leaves `timeout` out then. The
            // spec reads that as "answer now", but continuwuity waits 30 s. Zero means the same.
            .requires_timeout(|list| {
                if list.is_fully_loaded() { PollTimeout::Default } else { PollTimeout::Some(0) }
            });
        let updates = client.subscribe_to_all_room_updates();
        let sync = client
            .sliding_sync("vena")
            .map_err(|e| OpError::new("internal", e.to_string()))?
            // Vena shows nobody typing, and every key somebody pressed in any room would end the
            // wait for news. Said first: what is set already, `with_all_extensions` leaves alone.
            .with_typing_extension(no_typing())
            .with_all_extensions()
            // The next process goes on where this one stopped.
            .share_pos()
            .poll_timeout(LONG_POLL)
            .add_list(list)
            .build()
            .await?;
        let all = sync.on_list("all", |list| std::future::ready(list.clone())).await;
        let all = all.ok_or_else(|| OpError::new("internal", "the room list is missing"))?;
        Ok(Self::Sliding { sync: Box::new(sync), updates, all })
    }

    /// For a server that forgot the sync and sends every room again: in small rounds, because all
    /// rooms in one answer may take longer than a request is given.
    fn start_over(&self) {
        if let Self::Sliding { all, .. } = self {
            all.set_sync_mode(SlidingSyncMode::new_growing(ROOMS_A_ROUND));
        }
    }

    /// One round: what changed, and whether everything is there now. `hurry` replaces a request
    /// that waits for news by a new one, which first sends what the encryption has to ask or tell.
    ///
    /// But for the first round, the SDK's updates are passed on as soon as it gives them out, while
    /// the round goes on. What is returned is what has not been: the caller notes and tells it.
    async fn next(
        &mut self,
        client: &Client,
        first: bool,
        news: bool,
        hurry: &Notify,
        relay: &mut Relay,
    ) -> Result<(Vec<RoomUpdates>, bool), OpError> {
        match self {
            Self::Classic => {
                let wait = if first { Duration::ZERO } else { LONG_POLL };
                let settings = SyncSettings::new()
                    .timeout(wait)
                    .filter(Filter::FilterDefinition(FilterDefinition::with_lazy_loading()));
                Ok((vec![client.sync_once(settings).await?.rooms], true))
            }
            Self::Sliding { sync, updates, all } => {
                let mut changed = Vec::new();
                let mut unfinished = None;
                {
                    // The SDK takes an answer in on a task of its own, so that goes on while an
                    // update is passed on here and the stream is not looked at.
                    let mut rounds = std::pin::pin!(sync.sync());
                    let mut replaced = false;
                    loop {
                        tokio::select! {
                            biased;
                            round = rounds.next() => {
                                round.ok_or_else(OpError::closing)??;
                                break;
                            }
                            // The first round keeps its updates until it has ended, but for the
                            // answer to a replaced request, if that was there already: the SDK
                            // finishes taking it in, and it must not wait for the new request.
                            update = updates.recv(), if !first || replaced => match update {
                                Ok(update) if first => {
                                    changed.push(update);
                                    break;
                                }
                                Ok(update) => {
                                    if unfinished.is_none() {
                                        unfinished = Some(relay.unfinished.clone().lock_owned().await);
                                    }
                                    relay.note(client, &update).await;
                                    if relay.listening(news) {
                                        relay.tell(client, &update).await;
                                    }
                                }
                                Err(_) => relay.ahead.distrust(),
                            },
                            // Without an answer nothing is lost: the new request asks from the
                            // same position on.
                            _ = hurry.notified() => {
                                rounds.set(sync.sync());
                                replaced = true;
                            }
                        }
                    }
                }
                loop {
                    match updates.try_recv() {
                        Ok(update) => changed.push(update),
                        Err(broadcast::error::TryRecvError::Lagged(_)) => relay.ahead.distrust(),
                        Err(_) => break,
                    }
                }
                Ok((changed, matches!(all.state(), SlidingSyncListLoadingState::FullyLoaded)))
            }
        }
    }
}

/// Waits for what the SDK prepares of the encryption, as far as the first sync needs it. It also
/// asks the server about the recovery key, a round trip of its own. That has to come first while
/// this device may still be sent secrets, so that somebody listens for them. A device that has
/// synced before, holds the keys that sign devices and has its backup on needs none, and syncs
/// beside the rest.
async fn prepare(client: &Client, synced_before: bool, mut set_up: watch::Receiver<bool>) {
    let status = client.encryption().cross_signing_status().await;
    let complete = synced_before && status.is_some_and(|status| status.is_complete());
    let mut backups = client.encryption().backups().state_stream();
    // The SDK turns the backup on from the stored key, before it asks the server anything. Old
    // messages need that, so it is waited for and not only looked for.
    let backup_on = async {
        while let Some(state) = backups.next().await {
            if matches!(state, Ok(BackupState::Enabled)) {
                return;
            }
        }
    };
    let all = set_up.wait_for(|done| *done);
    if !complete {
        let _ = all.await;
        return;
    }
    tokio::select! {
        _ = all => {}
        () = backup_on => {}
    }
}

/// Takes what sync brought to those who keep count of it and to those who listen.
struct Relay {
    me: String,
    events: broadcast::Sender<Arc<Value>>,
    activity: Activity,
    ahead: Arc<Ahead>,
    /// The invitations already told.
    announced: HashSet<String>,
    /// See `Session::unfinished`.
    unfinished: Arc<AsyncMutex<()>>,
}

impl Relay {
    /// To be called once for every update, before any of it is told.
    async fn note(&mut self, client: &Client, rooms: &RoomUpdates) {
        // First of all: a page without it must not be given out from here on.
        self.ahead.note(rooms);
        self.activity.note(client, rooms).await;
        forget_answered(rooms, &mut self.announced);
    }

    /// Telling asks who the senders are, which may ask the server, and is of no use without
    /// anyone to tell or for what is not news.
    fn listening(&self, news: bool) -> bool {
        news && self.events.receiver_count() > 0
    }

    async fn tell(&mut self, client: &Client, rooms: &RoomUpdates) {
        publish(client, &self.me, rooms, &self.events, &mut self.announced).await;
    }
}

async fn keep_synced(
    client: Client,
    mut relay: Relay,
    state: watch::Sender<Sync>,
    told: watch::Sender<bool>,
    hurry: Arc<Notify>,
    set_up: watch::Receiver<bool>,
) {
    let synced = client.state_store().get_custom_value(SYNCED).await.ok().flatten();
    // On a new device the first sync brings old messages, which are history rather than news. So
    // does one that starts over, perhaps in the process before this one.
    let mut news = synced.as_deref() == Some(WHOLE);
    let mut starting_over = synced.is_some() && !news;
    prepare(&client, news, set_up).await;
    let mut first = true;
    let mut pause = Duration::from_secs(1);
    let mut source = match Source::new(&client, news).await {
        Ok(source) => source,
        Err(error) => {
            state.send_replace(Sync::Failed(error));
            return;
        }
    };
    loop {
        match source.next(&client, first, news, &hurry, &mut relay).await {
            Ok((changed, complete)) => {
                for rooms in &changed {
                    relay.note(&client, rooms).await;
                }
                pause = Duration::from_secs(1);
                let tell = relay.listening(news);
                // A returning account knows its rooms; a new one waits until all have arrived.
                if complete || news {
                    if first || starting_over {
                        remember(&client, WHOLE).await;
                    }
                    if std::mem::take(&mut starting_over) {
                        // Once more, for what came since the first time and was not told either.
                        let _ = relay.events.send(Arc::new(json!({ "type": "gap" })));
                    }
                    first = false;
                    news = true;
                    state.send_replace(Sync::Ready);
                }
                // Only now: nothing that waits for the sync needs what is told here.
                if tell {
                    for rooms in &changed {
                        relay.tell(&client, rooms).await;
                    }
                }
                if !first {
                    told.send_replace(true);
                }
            }
            Err(error) => {
                // A round that failed may have taken events with it.
                relay.ahead.distrust();
                if error.message.contains("M_UNKNOWN_POS") {
                    // The server forgot this sync and starts over: with rooms we know, so nothing
                    // of what comes now is news, and what was missed is for the reader to fetch.
                    // Written down, because the next process may have to finish it.
                    news = false;
                    starting_over = true;
                    remember(&client, STARTING_OVER).await;
                    source.start_over();
                    let _ = relay.events.send(Arc::new(json!({ "type": "gap" })));
                    continue;
                }
                let fatal = error.code == "not_logged_in";
                let _ = relay
                    .events
                    .send(Arc::new(json!({ "type": "sync_error", "error": error.to_json() })));
                // A dropped connection later on does not make what we have unusable.
                if first || fatal {
                    state.send_replace(Sync::Failed(error));
                }
                if fatal {
                    return;
                }
                sleep(pause).await;
                pause = (pause * 2).min(Duration::from_secs(30));
            }
        }
    }
}

/// Where the store says how far the sync has come: nothing on a new device, then one of the two.
const SYNCED: &[u8] = b"vena.synced";
const WHOLE: &[u8] = b"1";
const STARTING_OVER: &[u8] = b"again";

async fn remember(client: &Client, how_far: &[u8]) {
    let _ = client.state_store().set_custom_value_no_read(SYNCED, how_far.to_vec()).await;
}

async fn publish(
    client: &Client,
    me: &str,
    rooms: &RoomUpdates,
    events: &broadcast::Sender<Arc<Value>>,
    announced: &mut HashSet<String>,
) {
    for (room_id, update) in &rooms.joined {
        let Some(room) = client.get_room(room_id) else { continue };
        let name = room_name(&room).await;
        if update.timeline.limited {
            let gap = json!({ "type": "gap", "room_id": room_id, "room_name": name });
            let _ = events.send(Arc::new(gap));
        }
        // Most rounds bring nothing but state and receipts, which need no look at the senders.
        let wanted: Vec<TimelineEvent> = update
            .timeline
            .events
            .iter()
            .filter(|event| {
                let raw = event.raw().deserialize_as_unchecked::<Value>();
                raw.is_ok_and(|raw| timeline::classify(&raw, me).is_some())
            })
            .cloned()
            .collect();
        let marked = if wanted.is_empty() { Vec::new() } else { trust::mark(&room, &wanted).await };
        for (event, mut raw) in wanted.iter().zip(marked) {
            // An edit nobody vouches for is an event of its own, with its own doubt. It must not
            // hide in the message it replaces, which may well be proven.
            trust::drop_doubtful_edit(&mut raw);
            if let Some(item) = timeline::classify(&raw, me) {
                let mut live = timeline::live(item, room_id.as_str(), &name);
                live["proven"] = json!(!trust::is_doubtful(&raw));
                // What the account's push rules say, so that muted rooms stay quiet.
                if raw["sender"] != me
                    && event.push_actions().is_some_and(|a| a.iter().any(Action::should_notify))
                {
                    live["notify"] = json!(true);
                }
                let _ = events.send(Arc::new(live));
            }
        }
    }
    for room_id in rooms.invited.keys() {
        if let Some(room) = client.get_room(room_id)
            && announced.insert(room_id.to_string())
        {
            let inviter = room.invite_details().await.ok().and_then(|i| i.inviter);
            let event = json!({
                "type": "invite", "room_id": room_id, "room_name": room_name(&room).await,
                "sender": inviter.map(|m| m.user_id().to_string()),
            });
            let _ = events.send(Arc::new(event));
        }
    }
}

/// An invitation that was taken or turned down is news again when it comes once more.
fn forget_answered(rooms: &RoomUpdates, announced: &mut HashSet<String>) {
    for room_id in rooms.left.keys().chain(rooms.joined.keys()) {
        announced.remove(room_id.as_str());
    }
}

pub async fn room_name(room: &Room) -> String {
    match room.display_name().await {
        Ok(name) => name.to_string(),
        Err(_) => room.room_id().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_used_only_where_the_server_has_them() {
        let server = |more: Value| {
            let mut metadata = json!({
                "issuer": "https://hs/", "authorization_endpoint": "https://hs/authorize",
                "token_endpoint": "https://hs/token", "registration_endpoint": "https://hs/register",
                "revocation_endpoint": "https://hs/revoke", "response_types_supported": ["code"],
                "response_modes_supported": ["query", "fragment"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
            });
            metadata.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            serde_json::from_value::<AuthorizationServerMetadata>(metadata).unwrap()
        };
        assert!(!has_device_codes(&server(json!({}))));
        let grants = json!([
            "authorization_code",
            "refresh_token",
            "urn:ietf:params:oauth:grant-type:device_code"
        ]);
        assert!(!has_device_codes(&server(json!({ "grant_types_supported": grants }))));
        assert!(has_device_codes(&server(json!({
            "grant_types_supported": grants, "device_authorization_endpoint": "https://hs/device",
        }))));
    }

    #[test]
    fn databases_are_optimised_once_a_day() {
        let now = SystemTime::now();
        let hours = |n: u64| Duration::from_secs(n * 60 * 60);
        assert!(optimize_due(None, now));
        assert!(!optimize_due(Some(now), now));
        assert!(!optimize_due(Some(now - hours(23)), now));
        assert!(optimize_due(Some(now - hours(24)), now));
        assert!(optimize_due(Some(now + hours(1)), now));
    }

    #[test]
    fn a_known_account_asks_for_all_its_rooms_at_once() {
        assert_eq!(batch_size(false, 0), 50);
        assert_eq!(batch_size(false, 300), 50);
        assert_eq!(batch_size(true, 0), 50);
        assert_eq!(batch_size(true, 300), 350);
        assert_eq!(batch_size(true, usize::MAX), u32::MAX);
    }

    #[tokio::test]
    #[ignore = "asks matrix.org, to see that the HTTP client of `build` speaks TLS"]
    async fn https_works() {
        let url = "https://matrix.org/_matrix/client/versions";
        let answer = http_client().unwrap().get(url).send().await.unwrap();
        assert!(answer.status().is_success());
        assert!(answer.text().await.unwrap().contains("versions"));
    }

    #[test]
    fn keys_survive_being_written_down() {
        let text = random_hex().unwrap();
        let key = from_hex(&text).unwrap();
        assert_eq!(key.iter().map(|b| format!("{b:02x}")).collect::<String>(), text);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex(&"é".repeat(32)), None);
    }
}
