//! One logged-in account: its client, its stores and the loop that keeps them in sync.

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::StreamExt;
use matrix_sdk::{
    AuthSession, Client, Room, RoomState, SqliteStoreConfig,
    authentication::{
        matrix::MatrixSession,
        oauth::{
            ClientRegistrationData, OAuthSession,
            registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType},
        },
    },
    config::{RequestConfig, SyncSettings},
    cross_process_lock::CrossProcessLockConfig,
    deserialized_responses::TimelineEvent,
    encryption::{BackupDownloadStrategy, EncryptionSettings},
    ruma::{
        api::client::{
            discovery::get_authorization_server_metadata::v1::{
                AuthorizationServerMetadata, GrantType,
            },
            filter::FilterDefinition,
            sync::sync_events::v3::Filter,
        },
        events::StateEventType,
        push::Action,
        serde::Raw,
    },
    sliding_sync::{
        SlidingSync, SlidingSyncList, SlidingSyncListLoadingState, SlidingSyncMode, Version,
        VersionBuilder,
    },
    store::RoomLoadSettings,
    sync::RoomUpdates,
    utils::local_server::LocalServerBuilder,
};
use matrix_sdk_base::crypto::CollectStrategy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, broadcast, watch},
    time::{sleep, timeout},
};

use crate::{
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
    pub reader: Reader,
    activity: Activity,
    sync: watch::Receiver<Sync>,
    /// Ends the wait of the sync, see `Source::next`.
    hurry: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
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

async fn build(
    homeserver: &str,
    store: &Path,
    store_key: &str,
    sync: VersionBuilder,
    share_with_all: bool,
) -> Result<Client, OpError> {
    // A key and not a passphrase: stretching one took over a second in every process.
    let key = from_hex(store_key)
        .ok_or_else(|| OpError::new("internal", "the database key in session.json is damaged"))?;
    let store = SqliteStoreConfig::new(store).key(Some(&key)).pool_max_size(CONNECTIONS);
    let builder = Client::builder();
    // A URL is taken as it is; a bare server name goes through .well-known discovery.
    let builder = if homeserver.contains("://") {
        builder.homeserver_url(homeserver)
    } else {
        builder.server_name_or_homeserver_url(homeserver)
    };
    builder
        .sqlite_store_with_config_and_cache_path(store, None::<&Path>)
        // The lock of `Host` keeps other processes out. The SDK would guard against them as well, by
        // writing to the database, and waiting for the disk, at every use of what it caches.
        .cross_process_store_config(CrossProcessLockConfig::SingleProcess)
        .user_agent(concat!("vena/", env!("CARGO_PKG_VERSION")))
        .request_config(RequestConfig::new().timeout(Duration::from_secs(60)).retry_limit(3))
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
        .map_err(|e| OpError::new("network", format!("cannot reach {homeserver}: {}", chain(&e))))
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
        let client =
            build(&saved.homeserver, &store, &saved.store_key, sync, saved.share_with_all).await?;
        keep_tokens(&client, data_dir)?;
        if let Some(session) = saved.oauth {
            client.oauth().restore_session(session, RoomLoadSettings::default()).await?;
        } else if let Some(session) = saved.session {
            client.matrix_auth().restore_session(session, RoomLoadSettings::default()).await?;
        } else {
            return Err(OpError::new("internal", "session.json holds no session"));
        }
        Ok(Some(Self::run(client, saved.share_with_all, events)))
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
            let client = match build(homeserver, &folder, &store_key, discover, false).await {
                Ok(client) => client,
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
            Ok(client)
        }
        .await;
        match result {
            Ok(client) => Ok(Self::run(client, false, events)),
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

    fn run(
        client: Client,
        share_with_all: bool,
        events: broadcast::Sender<Arc<Value>>,
    ) -> Arc<Self> {
        let (state, sync) = watch::channel(Sync::Starting);
        let me = client.user_id().map(ToString::to_string).unwrap_or_default();
        let activity = Activity::default();
        let flows = Flows::new(&client, events.clone());
        let reader = Reader::default();
        let hurry = Arc::new(Notify::new());
        let task = tokio::spawn(keep_synced(
            client.clone(),
            me.clone(),
            activity.clone(),
            state,
            events,
            hurry.clone(),
        ));
        Arc::new(Self { client, me, share_with_all, flows, reader, activity, sync, hurry, task })
    }

    /// When the last message was sent in a room, in ms since 1970; 0 when not known.
    pub fn last_active(&self, room_id: &str) -> u64 {
        let known = self.activity.0.lock().unwrap_or_else(|e| e.into_inner());
        known.get(room_id).copied().unwrap_or(0)
    }

    /// Waits until the state reflects the server. A failing first sync is reported, not waited out.
    pub async fn ready(&self) -> Result<(), OpError> {
        let mut sync = self.sync.clone();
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
        self.task.abort();
        // Let the aborted sync let go of the stores.
        for _ in 0..100 {
            if self.task.is_finished() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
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

impl Source {
    async fn new(client: &Client) -> Result<Self, OpError> {
        if matches!(client.sliding_sync_version(), Version::None) {
            return Ok(Self::Classic);
        }
        let state = STATE.iter().map(|(kind, key)| (kind.clone(), (*key).to_owned()));
        let packs = ROOM_PACKS.map(|kind| (StateEventType::from(kind), "*".to_owned()));
        let list = SlidingSyncList::builder("all")
            .sync_mode(SlidingSyncMode::new_growing(50))
            .timeline_limit(20)
            .required_state(state.chain(packs).collect());
        let updates = client.subscribe_to_all_room_updates();
        let sync = client
            .sliding_sync("vena")
            .map_err(|e| OpError::new("internal", e.to_string()))?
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

    /// One round: what changed, and whether everything is there now. `hurry` replaces a request
    /// that waits for news by a new one, which first sends what the encryption has to ask or tell.
    async fn next(
        &mut self,
        client: &Client,
        first: bool,
        hurry: &Notify,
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
                {
                    let mut rounds = std::pin::pin!(sync.sync());
                    let mut replaced = false;
                    loop {
                        tokio::select! {
                            biased;
                            round = rounds.next() => {
                                round.ok_or_else(OpError::closing)??;
                                break;
                            }
                            // The answer to the replaced request, if it was there already: the SDK
                            // finishes taking it in. It must not wait for the end of this round.
                            Ok(update) = updates.recv(), if replaced => {
                                changed.push(update);
                                break;
                            }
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
                        Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
                Ok((changed, matches!(all.state(), SlidingSyncListLoadingState::FullyLoaded)))
            }
        }
    }
}

async fn keep_synced(
    client: Client,
    me: String,
    activity: Activity,
    state: watch::Sender<Sync>,
    events: broadcast::Sender<Arc<Value>>,
    hurry: Arc<Notify>,
) {
    client.encryption().wait_for_e2ee_initialization_tasks().await;
    // On a new device the first sync brings old messages, which are history rather than news.
    let mut news = has_synced_before(&client).await;
    activity.load(&client).await;
    let mut first = true;
    let mut pause = Duration::from_secs(1);
    let mut announced_invites = HashSet::new();
    let mut source = match Source::new(&client).await {
        Ok(source) => source,
        Err(error) => {
            state.send_replace(Sync::Failed(error));
            return;
        }
    };
    loop {
        match source.next(&client, first, &hurry).await {
            Ok((changed, complete)) => {
                for rooms in &changed {
                    activity.note(&client, rooms).await;
                    if news {
                        publish(&client, &me, rooms, &events, &mut announced_invites).await;
                    }
                }
                pause = Duration::from_secs(1);
                // A returning account knows its rooms; a new one waits until all have arrived.
                if complete || news {
                    if first {
                        remember_synced(&client).await;
                    }
                    first = false;
                    news = true;
                    state.send_replace(Sync::Ready);
                }
            }
            Err(error) => {
                if error.message.contains("M_UNKNOWN_POS") {
                    // The server forgot this sync and starts over: with rooms we know, so nothing
                    // of what comes now is news, and what was missed is for the reader to fetch.
                    news = false;
                    let _ = events.send(Arc::new(json!({ "type": "gap" })));
                    continue;
                }
                let fatal = error.code == "not_logged_in";
                let _ = events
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

const SYNCED: &[u8] = b"vena.synced";

async fn remember_synced(client: &Client) {
    let _ = client.state_store().set_custom_value_no_read(SYNCED, b"1".to_vec()).await;
}

async fn has_synced_before(client: &Client) -> bool {
    matches!(client.state_store().get_custom_value(SYNCED).await, Ok(Some(_)))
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
    fn keys_survive_being_written_down() {
        let text = random_hex().unwrap();
        let key = from_hex(&text).unwrap();
        assert_eq!(key.iter().map(|b| format!("{b:02x}")).collect::<String>(), text);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex(&"é".repeat(32)), None);
    }
}
