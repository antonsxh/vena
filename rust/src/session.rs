//! One logged-in account: its client, its stores and the loop that keeps them in sync.

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use matrix_sdk::{
    Client, Room, SqliteStoreConfig,
    authentication::matrix::MatrixSession,
    config::{RequestConfig, SyncSettings},
    encryption::{BackupDownloadStrategy, EncryptionSettings},
    ruma::{
        api::client::{filter::FilterDefinition, sync::sync_events::v3::Filter},
        push::Action,
    },
    store::RoomLoadSettings,
    sync::SyncResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{broadcast, watch},
    time::{sleep, timeout},
};

use crate::{
    error::{OpError, chain},
    timeline,
    verify::Flows,
};

/// The first sync of a large account is slow; later ones answer at once.
const FIRST_SYNC: Duration = Duration::from_secs(300);
const LONG_POLL: Duration = Duration::from_secs(30);

/// What is kept between runs, in `session.json`, readable by the user only.
#[derive(Serialize, Deserialize, Clone)]
struct Saved {
    homeserver: String,
    store: String,
    /// The key of the databases, as hex.
    store_key: String,
    session: MatrixSession,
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
    pub flows: Flows,
    activity: Activity,
    sync: watch::Receiver<Sync>,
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

    async fn note(&self, client: &Client, response: &SyncResponse) {
        let bytes = {
            let mut known = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            for (room_id, update) in &response.rooms.joined {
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
    Password { user: String, password: String },
    Token(String),
    Sso,
}

/// 32 random bytes as hex.
pub fn random_hex() -> Result<String, OpError> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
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
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut file =
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)
}

async fn build(homeserver: &str, store: &Path, store_key: &str) -> Result<Client, OpError> {
    // A key and not a passphrase: stretching one took over a second in every process.
    let key = from_hex(store_key)
        .ok_or_else(|| OpError::new("internal", "the database key in session.json is damaged"))?;
    let store = SqliteStoreConfig::new(store).key(Some(&key));
    let builder = Client::builder();
    // A URL is taken as it is; a bare server name goes through .well-known discovery.
    let builder = if homeserver.contains("://") {
        builder.homeserver_url(homeserver)
    } else {
        builder.server_name_or_homeserver_url(homeserver)
    };
    builder
        .sqlite_store_with_config_and_cache_path(store, None::<&Path>)
        .user_agent(concat!("vena/", env!("CARGO_PKG_VERSION")))
        .request_config(RequestConfig::new().timeout(Duration::from_secs(60)).retry_limit(3))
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

impl Session {
    /// The saved account, or `None` when nobody is logged in.
    pub async fn restore(
        data_dir: &Path,
        events: broadcast::Sender<Arc<Value>>,
    ) -> Result<Option<Arc<Self>>, OpError> {
        let text = match std::fs::read_to_string(session_file(data_dir)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let saved: Saved = serde_json::from_str(&text)
            .map_err(|e| OpError::new("internal", format!("session.json is damaged: {e}")))?;
        let client =
            build(&saved.homeserver, &data_dir.join(&saved.store), &saved.store_key).await?;
        client.matrix_auth().restore_session(saved.session, RoomLoadSettings::default()).await?;
        Ok(Some(Self::run(client, events)))
    }

    pub async fn login(
        data_dir: &Path,
        homeserver: &str,
        credentials: Credentials,
        device_name: &str,
        events: broadcast::Sender<Arc<Value>>,
    ) -> Result<Arc<Self>, OpError> {
        let store_key = random_hex()?;
        // Every login is a new device, and a device needs a crypto store of its own.
        let store = format!("store-{}", &random_hex()?[..12]);
        let folder = data_dir.join(&store);
        let result = async {
            let client = build(homeserver, &folder, &store_key).await?;
            let auth = client.matrix_auth();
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
                    auth.login_sso(|url| async move {
                        eprintln!("Open this address in a browser on this computer:\n{url}");
                        Ok(())
                    })
                    .initial_device_display_name(device_name)
                    .await?;
                }
            }
            let session =
                auth.session().ok_or_else(|| OpError::new("internal", "login left no session"))?;
            let saved = Saved {
                homeserver: client.homeserver().to_string(),
                store: store.clone(),
                store_key: store_key.clone(),
                session,
            };
            let text = serde_json::to_vec_pretty(&saved)
                .map_err(|e| OpError::new("internal", e.to_string()))?;
            write_private(&session_file(data_dir), &text)?;
            Ok(client)
        }
        .await;
        match result {
            Ok(client) => Ok(Self::run(client, events)),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&folder);
                Err(error)
            }
        }
    }

    /// Ends the session on the server, unless `local`, and removes what is stored here.
    pub async fn logout(&self, data_dir: &Path, local: bool) -> Result<(), OpError> {
        if !local {
            self.client.matrix_auth().logout().await?;
        }
        self.stop().await;
        let text = std::fs::read_to_string(session_file(data_dir))?;
        std::fs::remove_file(session_file(data_dir))?;
        if let Ok(saved) = serde_json::from_str::<Saved>(&text)
            && saved.store.starts_with("store-")
            && !saved.store.contains(['/', '.'])
        {
            std::fs::remove_dir_all(data_dir.join(saved.store))?;
        }
        Ok(())
    }

    fn run(client: Client, events: broadcast::Sender<Arc<Value>>) -> Arc<Self> {
        let (state, sync) = watch::channel(Sync::Starting);
        let me = client.user_id().map(ToString::to_string).unwrap_or_default();
        let activity = Activity::default();
        let flows = Flows::new(&client, events.clone());
        let task =
            tokio::spawn(keep_synced(client.clone(), me.clone(), activity.clone(), state, events));
        Arc::new(Self { client, me, flows, activity, sync, task })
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

async fn keep_synced(
    client: Client,
    me: String,
    activity: Activity,
    state: watch::Sender<Sync>,
    events: broadcast::Sender<Arc<Value>>,
) {
    client.encryption().wait_for_e2ee_initialization_tasks().await;
    // On a new device the first sync brings old messages, which are history rather than news.
    let mut news = has_synced_before(&client).await;
    activity.load(&client).await;
    let mut first = true;
    let mut pause = Duration::from_secs(1);
    let mut announced_invites = HashSet::new();
    loop {
        let wait = if first { Duration::ZERO } else { LONG_POLL };
        let settings = SyncSettings::new()
            .timeout(wait)
            .filter(Filter::FilterDefinition(FilterDefinition::with_lazy_loading()));
        match client.sync_once(settings).await {
            Ok(response) => {
                activity.note(&client, &response).await;
                if news {
                    publish(&client, &me, &response, &events, &mut announced_invites).await;
                }
                news = true;
                first = false;
                pause = Duration::from_secs(1);
                state.send_replace(Sync::Ready);
            }
            Err(error) => {
                let error = OpError::from(error);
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

async fn has_synced_before(client: &Client) -> bool {
    let key = matrix_sdk::store::StateStoreDataKey::SyncToken;
    matches!(client.state_store().get_kv_data(key).await, Ok(Some(_)))
}

async fn publish(
    client: &Client,
    me: &str,
    response: &SyncResponse,
    events: &broadcast::Sender<Arc<Value>>,
    announced: &mut HashSet<String>,
) {
    for (room_id, update) in &response.rooms.joined {
        let Some(room) = client.get_room(room_id) else { continue };
        let name = room_name(&room).await;
        if update.timeline.limited {
            let gap = json!({ "type": "gap", "room_id": room_id, "room_name": name });
            let _ = events.send(Arc::new(gap));
        }
        for event in &update.timeline.events {
            let Ok(raw) = event.raw().deserialize_as_unchecked::<Value>() else { continue };
            if let Some(item) = timeline::classify(&raw, me) {
                let mut live = timeline::live(item, room_id.as_str(), &name);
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
    for room_id in response.rooms.invited.keys() {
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
    for room_id in response.rooms.left.keys().chain(response.rooms.joined.keys()) {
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
    fn keys_survive_being_written_down() {
        let text = random_hex().unwrap();
        let key = from_hex(&text).unwrap();
        assert_eq!(key.iter().map(|b| format!("{b:02x}")).collect::<String>(), text);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex(&"é".repeat(32)), None);
    }
}
