//! The operations: JSON arguments in, JSON data out. The Blood side names and documents them.
//!
//! `request` is `{"op", "args", "policy"}`. The policy narrows what a caller may touch and is
//! checked here, next to the effect: `rooms` lists the only rooms allowed, `root` is the only
//! folder files may be read from or written to.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use matrix_sdk::{
    Room, RoomMemberships, RoomState,
    attachment::{
        AttachmentConfig, AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo, BaseVideoInfo,
    },
    deserialized_responses::TimelineEvent,
    encryption::recovery::RecoveryState,
    media::{MediaFormat, MediaRequestParameters},
    room::{
        IncludeRelations, MessagesOptions, Receipts, RelationsOptions,
        edit::EditedContent,
        reply::{EnforceThread, Reply},
    },
    ruma::{
        EventId, OwnedEventId, OwnedTransactionId, OwnedUserId, RoomAliasId, RoomId, RoomOrAliasId, UInt,
        api::client::room::create_room,
        assign,
        events::{
            InitialStateEvent, Mentions,
            reaction::ReactionEventContent,
            receipt::{ReceiptThread, ReceiptType},
            relation::{Annotation, RelationType},
            room::{
                encryption::RoomEncryptionEventContent,
                message::{
                    AddMentions, MessageType, ReplyWithinThread, RoomMessageEventContent,
                    TextMessageEventContent,
                },
            },
        },
    },
};
use serde_json::{Value, json};
use tokio::{sync::broadcast, time::Instant};

use crate::{
    error::{OpError, OpResult},
    host::Host,
    session::{Credentials, Session, room_name},
    timeline::{self, Item, Want},
};

const MAX_LIMIT: u64 = 200;
const MAX_FILE: u64 = 200 * 1024 * 1024;

/// Whether losing the answer leaves nothing to worry about: reads, and sends, whose transaction id
/// makes the homeserver recognise the second attempt.
pub fn repeatable(op: &str) -> bool {
    matches!(
        op,
        "status" | "rooms" | "room" | "members" | "messages" | "event" | "inbox" | "wait" | "send"
            | "edit" | "react" | "redact" | "send_file" | "read" | "typing"
    )
}

/// Operations that send an event, and so carry a transaction id the homeserver deduplicates by.
pub fn is_send(op: &str) -> bool {
    matches!(op, "send" | "edit" | "react" | "redact" | "send_file")
}

pub struct Args<'a> {
    args: &'a Value,
    policy: &'a Value,
}

impl<'a> Args<'a> {
    fn str(&self, key: &str) -> Option<&'a str> {
        self.args[key].as_str().filter(|s| !s.is_empty())
    }

    fn need(&self, key: &str) -> Result<&'a str, OpError> {
        self.str(key).ok_or_else(|| OpError::invalid(format!("`{key}` is required")))
    }

    fn flag(&self, key: &str) -> bool {
        self.args[key].as_bool().unwrap_or(false)
    }

    fn limit(&self, default: u64) -> u64 {
        self.args["limit"].as_u64().unwrap_or(default).clamp(1, MAX_LIMIT)
    }

    fn list(&self, key: &str) -> Vec<&'a str> {
        self.args[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
    }

    fn event(&self, key: &str) -> Result<Option<OwnedEventId>, OpError> {
        self.str(key)
            .map(|id| OwnedEventId::try_from(id).map_err(|_| OpError::invalid(format!("`{key}`: `{id}` is not an event ID (they start with $)"))))
            .transpose()
    }

    fn need_event(&self, key: &str) -> Result<OwnedEventId, OpError> {
        self.need(key)?;
        self.event(key)?.ok_or_else(|| OpError::invalid(format!("`{key}` is required")))
    }

    fn users(&self, key: &str) -> Result<Vec<OwnedUserId>, OpError> {
        self.list(key).into_iter().map(user).collect()
    }

    fn txn(&self) -> Result<OwnedTransactionId, OpError> {
        Ok(OwnedTransactionId::from(self.need("txn_id")?))
    }

    /// The room an operation names, within what the policy allows.
    fn room(&self, session: &Session) -> Result<Room, OpError> {
        self.find_room(session, self.need("room")?)
    }

    fn find_room(&self, session: &Session, name: &str) -> Result<Room, OpError> {
        let room = resolve(session, name)?;
        if !room_allowed(self.policy, room.room_id().as_str()) {
            return Err(OpError::new("denied", format!("`{name}` is outside the rooms this server may use")));
        }
        Ok(room)
    }

    /// Joining, creating and leaving change which rooms there are.
    fn unrestricted(&self) -> Result<(), OpError> {
        if self.policy["rooms"].is_array() {
            return Err(OpError::new("denied", "this server is limited to a fixed set of rooms"));
        }
        Ok(())
    }

    /// A path the policy allows. `existing` paths are resolved whole, new ones by their folder.
    fn path(&self, path: &str, existing: bool) -> Result<PathBuf, OpError> {
        let path = Path::new(path);
        let fail = |e: std::io::Error| OpError::new("io", format!("{}: {e}", path.display()));
        let real = if existing {
            path.canonicalize().map_err(fail)?
        } else {
            let name = path.file_name().ok_or_else(|| OpError::invalid("`path` names no file"))?;
            let folder = path.parent().unwrap_or(Path::new("/"));
            folder.canonicalize().map_err(fail)?.join(name)
        };
        if let Some(root) = self.policy["root"].as_str() {
            let root = Path::new(root).canonicalize().map_err(fail)?;
            if !real.starts_with(&root) {
                return Err(OpError::new("denied", format!("{} is outside {}", real.display(), root.display())));
            }
        }
        Ok(real)
    }
}

fn room_allowed(policy: &Value, room_id: &str) -> bool {
    match policy["rooms"].as_array() {
        Some(rooms) => rooms.iter().any(|r| r == room_id),
        None => true,
    }
}

/// Whether a live event may reach the caller that asked for `request`.
pub fn visible(request: &Value, event: &Value) -> bool {
    match event["room_id"].as_str() {
        Some(room_id) => {
            room_allowed(&request["policy"], room_id)
                && request["args"]["room"].as_str().is_none_or(|room| room == room_id)
        }
        None => true,
    }
}

fn user(id: &str) -> Result<OwnedUserId, OpError> {
    OwnedUserId::try_from(id)
        .map_err(|_| OpError::invalid(format!("`{id}` is not a user ID (like @name:server)")))
}

/// Finds a room by ID, alias, `@user` of a direct chat, or name. Never guesses between two.
fn resolve(session: &Session, name: &str) -> Result<Room, OpError> {
    let missing = || {
        OpError::new("not_found", format!("no room `{name}`"))
            .hint("`rooms` lists the rooms; join others by alias first")
    };
    if let Ok(id) = <&RoomId>::try_from(name) {
        return session.client.get_room(id).ok_or_else(missing);
    }
    let rooms = session.client.rooms();
    if let Ok(alias) = <&RoomAliasId>::try_from(name) {
        let found = rooms.into_iter().find(|r| {
            r.canonical_alias().is_some_and(|a| a == alias) || r.alt_aliases().iter().any(|a| a == alias)
        });
        return found.ok_or_else(missing);
    }
    if name.starts_with('@') {
        return session.client.get_dm_room(&user(name)?).ok_or_else(|| {
            missing().hint("there is no direct chat with this user yet: `create` one with `direct`")
        });
    }
    let named = |room: &Room| room.cached_display_name().map(|n| n.to_string());
    let open: Vec<Room> = rooms.into_iter().filter(|r| r.state() != RoomState::Left).collect();
    let exact: Vec<&Room> = open.iter().filter(|r| named(r).as_deref() == Some(name)).collect();
    let lower = name.to_lowercase();
    let matches = if exact.is_empty() {
        open.iter().filter(|r| named(r).is_some_and(|n| n.to_lowercase() == lower)).collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [] => Err(missing()),
        [room] => Ok((*room).clone()),
        many => Err(OpError::new("ambiguous", format!("{} rooms are called `{name}`", many.len()))
            .hint("use the room ID")
            .details(many.iter().map(|r| json!({ "room_id": r.room_id(), "topic": r.topic() })).collect())),
    }
}

pub async fn run(host: &Arc<Host>, request: &Value) -> OpResult {
    let op = request["op"].as_str().unwrap_or_default();
    let args = Args { args: &request["args"], policy: &request["policy"] };
    match op {
        "login" => return login(host, &args).await,
        "logout" => return logout(host, &args).await,
        "status" => return status(host).await,
        _ => {}
    }
    let session = host.session().await?;
    session.ready().await?;
    let s = &*session;
    match op {
        "rooms" => rooms(s, &args).await,
        "room" => room(s, &args).await,
        "members" => members(s, &args).await,
        "messages" => messages(s, &args).await,
        "event" => event(s, &args).await,
        "inbox" => inbox(s, &args).await,
        "wait" => wait(host, s, &args).await,
        "send" => send(s, &args).await,
        "edit" => edit(s, &args).await,
        "react" => react(s, &args).await,
        "redact" => redact(s, &args).await,
        "send_file" => send_file(s, &args).await,
        "download" => download(host, s, &args).await,
        "read" => read(s, &args).await,
        "typing" => {
            let room = args.room(s)?;
            room.typing_notice(!args.flag("stop")).await?;
            Ok(json!({ "room_id": room.room_id(), "typing": !args.flag("stop") }))
        }
        "create" => create(s, &args).await,
        "join" => join(s, &args).await,
        "leave" => {
            args.unrestricted()?;
            let room = args.room(s)?;
            room.leave().await?;
            Ok(json!({ "room_id": room.room_id(), "state": "left" }))
        }
        "invite" => {
            let (room, target) = (args.room(s)?, user(args.need("user")?)?);
            room.invite_user_by_id(&target).await?;
            Ok(json!({ "room_id": room.room_id(), "invited": target }))
        }
        "kick" => {
            let (room, target) = (args.room(s)?, user(args.need("user")?)?);
            room.kick_user(&target, args.str("reason")).await?;
            Ok(json!({ "room_id": room.room_id(), "kicked": target }))
        }
        "set_room" => set_room(s, &args).await,
        "recover" => {
            let recovery = s.client.encryption().recovery();
            recovery.recover(args.need("key")?).await.map_err(|e| {
                OpError::new("forbidden", format!("recovery failed: {}", crate::error::chain(&e)))
                    .hint("the recovery key or passphrase may be mistyped")
            })?;
            status(host).await
        }
        "create_recovery" => {
            let recovery = s.client.encryption().recovery();
            // Enabling again would replace the key that others may rely on.
            if recovery.state() != RecoveryState::Disabled {
                return Err(OpError::new("forbidden", "this account already has a recovery key")
                    .hint("use it with `recover`"));
            }
            let key = recovery.enable().wait_for_backups_to_upload().await.map_err(|e| {
                OpError::new("server", format!("no recovery key was created: {}", crate::error::chain(&e)))
            })?;
            Ok(json!({ "recovery_key": key }))
        }
        _ => Err(OpError::invalid(format!("unknown operation `{op}`"))),
    }
}

async fn status(host: &Arc<Host>) -> OpResult {
    let Some(session) = host.session.read().await.clone() else {
        return Ok(json!({ "logged_in": false, "data_dir": host.data_dir }));
    };
    // A network failure is part of the answer here, not a reason to give none.
    let sync_error = session.ready().await.err();
    let encryption = session.client.encryption();
    let verified = match encryption.get_own_device().await {
        Ok(Some(device)) => device.is_cross_signed_by_owner(),
        _ => false,
    };
    Ok(json!({
        "logged_in": sync_error.as_ref().is_none_or(|e| e.code != "not_logged_in"),
        "user_id": session.me,
        "device_id": session.client.device_id(),
        "homeserver": session.client.homeserver(),
        "synced": session.is_synced(),
        "sync_error": sync_error.map(|e| e.to_json()),
        "device_verified": verified,
        "recovery": format!("{:?}", encryption.recovery().state()).to_lowercase(),
        "rooms_joined": session.client.joined_rooms().len(),
        "rooms_invited": session.client.invited_rooms().len(),
        "host_pid": std::process::id(),
        "data_dir": host.data_dir,
    }))
}

async fn login(host: &Arc<Host>, args: &Args<'_>) -> OpResult {
    let _one = host.auth.lock().await;
    if let Some(session) = host.session.read().await.as_ref() {
        return Err(OpError::new("already_logged_in", format!("already logged in as {}", session.me))
            .hint("`vena logout` first, or use another --home"));
    }
    let credentials = if args.flag("sso") {
        Credentials::Sso
    } else if let Some(token) = args.str("token") {
        Credentials::Token(token.to_owned())
    } else {
        Credentials::Password {
            user: args.need("user")?.to_owned(),
            password: args.need("password")?.to_owned(),
        }
    };
    let homeserver = match (args.str("homeserver"), args.str("user")) {
        (Some(server), _) => server.to_owned(),
        // @name:server says where the account lives.
        (None, Some(id)) => user(id).map(|u| u.server_name().to_string()).map_err(|_| {
            OpError::invalid("`homeserver` is required unless `user` is a full @name:server")
        })?,
        _ => return Err(OpError::invalid("`homeserver` is required")),
    };
    let device = args.str("device_name").unwrap_or("vena");
    let session =
        Session::login(&host.data_dir, &homeserver, credentials, device, host.events.clone()).await?;
    *host.session.write().await = Some(session);
    status(host).await
}

async fn logout(host: &Arc<Host>, args: &Args<'_>) -> OpResult {
    let _one = host.auth.lock().await;
    let session = host.session().await?;
    session.logout(&host.data_dir, args.flag("local")).await?;
    *host.session.write().await = None;
    Ok(json!({ "logged_in": false, "user_id": session.me }))
}

async fn summary(s: &Session, room: &Room) -> Value {
    let counts = room.unread_notification_counts();
    json!({
        "room_id": room.room_id(),
        "name": room_name(room).await,
        "alias": room.canonical_alias(),
        "topic": room.topic(),
        "state": format!("{:?}", room.state()).to_lowercase(),
        "encrypted": room.encryption_state().is_encrypted(),
        "direct": room.is_dm(),
        "space": room.is_space(),
        "members": room.joined_members_count(),
        "unread": counts.notification_count,
        "mentions": counts.highlight_count,
        "last_active": s.last_active(room.room_id().as_str()),
    })
}

async fn rooms(s: &Session, args: &Args<'_>) -> OpResult {
    let filter = args.str("filter").map(str::to_lowercase);
    let mut found = Vec::new();
    for room in s.client.rooms() {
        let wanted = match room.state() {
            RoomState::Invited => true,
            RoomState::Joined => !args.flag("invites"),
            _ => false,
        };
        if !wanted || !room_allowed(args.policy, room.room_id().as_str()) {
            continue;
        }
        let summary = summary(s, &room).await;
        let unread = summary["unread"] != json!(0) || room.state() == RoomState::Invited;
        let named = |key: &str, text: &str| {
            summary[key].as_str().is_some_and(|value| value.to_lowercase().contains(text))
        };
        let matches =
            filter.as_ref().is_none_or(|f| named("name", f) || named("alias", f) || named("topic", f));
        if matches && (unread || !args.flag("unread")) {
            found.push(summary);
        }
    }
    let key = |room: &Value| {
        let number = |key: &str| room[key].as_u64().unwrap_or(0);
        let name = room["name"].as_str().unwrap_or("").to_lowercase();
        (room["state"] != "invited", number("unread") == 0, std::cmp::Reverse(number("last_active")), name)
    };
    found.sort_by_key(key);
    let total = found.len();
    found.truncate(args.limit(100) as usize);
    Ok(json!({ "rooms": found, "total": total }))
}

async fn room(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let mut out = summary(s, &room).await;
    let me = room.client().user_id().map(ToOwned::to_owned);
    if let Some(me) = me
        && let Ok(Some(member)) = room.get_member(&me).await
    {
        use matrix_sdk::ruma::events::{MessageLikeEventType, StateEventType};
        out["can"] = json!({
            "send": member.can_send_message(MessageLikeEventType::RoomMessage),
            "invite": member.can_invite(),
            "kick": member.can_kick(),
            "redact_others": member.can_redact_other(),
            "set_name": member.can_send_state(StateEventType::RoomName),
            "set_topic": member.can_send_state(StateEventType::RoomTopic),
        });
    }
    Ok(out)
}

async fn members(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let filter = args.str("filter").map(str::to_lowercase);
    let members = room.members(RoomMemberships::JOIN | RoomMemberships::INVITE).await?;
    let mut out: Vec<Value> = members
        .iter()
        .map(|m| {
            json!({
                "user_id": m.user_id(), "name": m.name(),
                "membership": m.membership().as_str(),
                "role": format!("{:?}", m.suggested_role_for_power_level()).to_lowercase(),
            })
        })
        .filter(|m| {
            let has = |key: &str, f: &str| m[key].as_str().is_some_and(|v| v.to_lowercase().contains(f));
            filter.as_ref().is_none_or(|f| has("user_id", f) || has("name", f))
        })
        .collect();
    let total = out.len();
    out.truncate(args.limit(100) as usize);
    Ok(json!({ "room_id": room.room_id(), "members": out, "total": total }))
}

fn raw(event: &TimelineEvent) -> Option<Value> {
    event.raw().deserialize_as_unchecked::<Value>().ok()
}

/// The events as JSON, in order. Missing keys are fetched from the key backup first: the SDK does
/// that only in the background, which would leave this answer unreadable and the next one fine.
async fn readable(room: &Room, events: &[TimelineEvent]) -> Vec<Value> {
    let backups = room.client().encryption().backups();
    // Without the recovery key there is nothing to ask for.
    let enabled = backups.are_enabled().await;
    let mut fetched: HashMap<String, bool> = HashMap::new();
    let mut out = Vec::new();
    for event in events {
        let Some(mut value) = raw(event) else { continue };
        let locked = value["type"] == "m.room.encrypted";
        if let Some(key) = value["content"]["session_id"].as_str().filter(|_| enabled && locked) {
            let found = match fetched.get(key) {
                Some(found) => *found,
                None => {
                    let found = backups.download_room_key(room.room_id(), key).await.unwrap_or(false);
                    fetched.insert(key.to_owned(), found);
                    found
                }
            };
            if found
                && let Ok(event) = room.decrypt_event(event.raw().cast_ref_unchecked(), None).await
                && let Some(readable) = raw(&event)
            {
                value = readable;
            }
        }
        out.push(value);
    }
    out
}

/// One event from the server, decrypted if at all possible.
async fn fetch(room: &Room, id: &EventId) -> Result<Value, OpError> {
    let event = room.event(id, None).await?;
    let value = readable(room, std::slice::from_ref(&event)).await.pop();
    value.ok_or_else(|| OpError::new("internal", "the event is not valid JSON"))
}

/// Messages up to `limit`, oldest first, and the token for the ones before them.
async fn history(
    room: &Room,
    me: &str,
    limit: u64,
    before: Option<&str>,
) -> Result<(Vec<Value>, Option<String>), OpError> {
    let mut from = before.map(ToOwned::to_owned);
    // Newest first, the way the server pages backwards.
    let mut events: Vec<Value> = Vec::new();
    // Rooms full of joins and reactions need several pages for a few messages, but not endless ones.
    for _ in 0..8 {
        let mut options = MessagesOptions::backward().from(from.as_deref());
        options.limit = UInt::try_from(limit.max(20)).unwrap_or_default();
        let page = room.messages(options).await?;
        events.extend(readable(room, &page.chunk).await);
        from = page.end.filter(|_| !page.chunk.is_empty());
        let count = events
            .iter()
            .filter(|e| matches!(timeline::classify(e, me), Some(Item::Message(_))))
            .count();
        if from.is_none() || count as u64 >= limit {
            break;
        }
    }
    events.reverse();
    Ok((timeline::fold(&events, me), from))
}

async fn messages(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let limit = args.limit(30);
    let (messages, next) = match args.event("thread")? {
        Some(root) => {
            let options = RelationsOptions {
                from: args.str("before").map(ToOwned::to_owned),
                limit: UInt::try_from(limit).ok(),
                include_relations: IncludeRelations::RelationsOfType(RelationType::Thread),
                ..RelationsOptions::default()
            };
            let page = room.relations(root.clone(), options).await?;
            let mut events = readable(&room, &page.chunk).await;
            if page.next_batch_token.is_none() {
                events.push(fetch(&room, &root).await?);
            }
            events.reverse();
            (timeline::fold(&events, &s.me), page.next_batch_token)
        }
        None => history(&room, &s.me, limit, args.str("before")).await?,
    };
    Ok(json!({
        "room_id": room.room_id(), "room_name": room_name(&room).await,
        "messages": messages, "before": next,
    }))
}

async fn event(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let raw = fetch(&room, &args.need_event("event")?).await?;
    let message = timeline::fold(std::slice::from_ref(&raw), &s.me).pop();
    Ok(json!({ "room_id": room.room_id(), "message": message, "raw": raw }))
}

async fn inbox(s: &Session, args: &Args<'_>) -> OpResult {
    let per_room = args.limit(20);
    let me = user(&s.me)?;
    let mut out = Vec::new();
    for room in s.client.joined_rooms() {
        let counts = room.unread_notification_counts();
        let wanted = if args.flag("mentions") { counts.highlight_count } else { counts.notification_count };
        if !room_allowed(args.policy, room.room_id().as_str()) || (wanted == 0 && !room.is_marked_unread()) {
            continue;
        }
        let mut read = Vec::new();
        for kind in [ReceiptType::Read, ReceiptType::ReadPrivate] {
            let receipt = room.load_user_receipt(kind, &ReceiptThread::Unthreaded, &me).await?;
            read.extend(receipt.map(|(id, _)| id.to_string()));
        }
        let (mut messages, _) = history(&room, &s.me, per_room, None).await?;
        let last_read = messages
            .iter()
            .rposition(|m| m["own"] == json!(true) || read.iter().any(|id| m["event_id"] == id.as_str()));
        let complete = last_read.is_some();
        if let Some(at) = last_read {
            messages.drain(..=at);
        }
        let extra = messages.len().saturating_sub(per_room as usize);
        messages.drain(..extra);
        out.push(json!({
            "room_id": room.room_id(), "name": room_name(&room).await,
            "unread": counts.notification_count, "mentions": counts.highlight_count,
            "messages": messages, "more": extra > 0 || !complete,
        }));
    }
    let invites: Vec<Value> = {
        let mut all = Vec::new();
        for room in s.client.invited_rooms() {
            if room_allowed(args.policy, room.room_id().as_str()) {
                all.push(json!({ "room_id": room.room_id(), "name": room_name(&room).await }));
            }
        }
        all
    };
    Ok(json!({ "rooms": out, "invites": invites }))
}

async fn wait(host: &Arc<Host>, s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.str("room").map(|name| args.find_room(s, name)).transpose()?;
    let want = Want {
        room: room.as_ref().map(|r| r.room_id().to_string()),
        sender: args.str("sender").map(ToOwned::to_owned),
        contains: args.str("contains").map(ToOwned::to_owned),
        thread: args.str("thread").map(ToOwned::to_owned),
        mention: args.flag("mention"),
    };
    let seconds = args.args["timeout"].as_u64().unwrap_or(45).clamp(1, 3600);
    // Subscribe before looking back, so that nothing falls between the two.
    let mut events = host.events.subscribe();
    if let Some(after) = args.event("after")? {
        let room = room.ok_or_else(|| OpError::invalid("`after` needs `room`"))?;
        let (messages, _) = history(&room, &s.me, MAX_LIMIT, None).await?;
        let Some(at) = messages.iter().position(|m| m["event_id"] == after.as_str()) else {
            return Err(OpError::new("not_found", format!("`{after}` is not among the last {MAX_LIMIT} messages"))
                .hint("read `messages` and pass the newest event ID"));
        };
        let room_id = room.room_id().as_str();
        if let Some(found) = messages[at + 1..].iter().find(|m| want.matches(room_id, m)) {
            return Ok(json!({ "room_id": room_id, "room_name": room_name(&room).await, "message": found }));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut closing = host.closing.subscribe();
    loop {
        let next = tokio::select! {
            next = tokio::time::timeout_at(deadline, events.recv()) => next,
            _ = closing.wait_for(|closing| *closing) => return Err(OpError::closing()),
        };
        let event = match next {
            Ok(Ok(event)) => event,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err(OpError::closing());
            }
            Err(_) => {
                return Err(OpError::new("timeout", format!("no matching message within {seconds} s")));
            }
        };
        let room_id = event["room_id"].as_str().unwrap_or_default();
        if event["type"] == "message"
            && room_allowed(args.policy, room_id)
            && want.matches(room_id, &event["message"])
        {
            return Ok(json!({
                "room_id": room_id, "room_name": event["room_name"], "message": event["message"]
            }));
        }
    }
}

fn text_content(args: &Args<'_>, body: &str) -> Result<RoomMessageEventContent, OpError> {
    let notice = args.flag("notice");
    Ok(match (args.str("format").unwrap_or("markdown"), notice) {
        ("markdown", false) => RoomMessageEventContent::text_markdown(body),
        ("markdown", true) => RoomMessageEventContent::notice_markdown(body),
        ("plain", false) => RoomMessageEventContent::text_plain(body),
        ("plain", true) => RoomMessageEventContent::notice_plain(body),
        (other, _) => return Err(OpError::invalid(format!("`format` is markdown or plain, not `{other}`"))),
    })
}

fn relation(args: &Args<'_>) -> Result<Option<Reply>, OpError> {
    let reply = |event_id, enforce_thread, add_mentions| {
        Some(Reply { event_id, enforce_thread, add_mentions })
    };
    Ok(match (args.event("reply_to")?, args.event("thread")?) {
        (Some(id), None) => reply(id, EnforceThread::MaybeThreaded, AddMentions::Yes),
        (None, Some(root)) => {
            reply(root, EnforceThread::Threaded(ReplyWithinThread::No), AddMentions::No)
        }
        (Some(id), Some(_)) => {
            reply(id, EnforceThread::Threaded(ReplyWithinThread::Yes), AddMentions::Yes)
        }
        (None, None) => None,
    })
}

async fn send(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let txn = args.txn()?;
    let mut content = text_content(args, args.need("body")?)?;
    let mentioned = args.users("mention")?;
    if let Some(reply) = relation(args)? {
        content = room.make_reply_event(content.into(), reply).await.map_err(related)?;
    }
    if !mentioned.is_empty() {
        content = content.add_mentions(Mentions::with_user_ids(mentioned));
    }
    let sent = room.send(content).with_transaction_id(txn.clone()).await?;
    Ok(json!({
        "room_id": room.room_id(), "event_id": sent.response.event_id, "txn_id": txn,
        "encrypted": sent.encryption_info.is_some(),
    }))
}

fn related(error: impl std::error::Error) -> OpError {
    OpError::new("not_found", crate::error::chain(&error))
}

async fn edit(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let target = args.need_event("event")?;
    let content = text_content(args, args.need("body")?)?;
    let content = room
        .make_edit_event(&target, EditedContent::RoomMessage(content.into()))
        .await
        .map_err(|e| OpError::new("forbidden", crate::error::chain(&e)))?;
    let sent = room.send(content).with_transaction_id(args.txn()?).await?;
    Ok(json!({ "room_id": room.room_id(), "event_id": sent.response.event_id, "edited": target }))
}

async fn react(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let target = args.need_event("event")?;
    let key = args.need("key")?.to_owned();
    let content = ReactionEventContent::new(Annotation::new(target.clone(), key));
    let sent = room.send(content).with_transaction_id(args.txn()?).await?;
    Ok(json!({ "room_id": room.room_id(), "event_id": sent.response.event_id, "target": target }))
}

async fn redact(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let target = args.need_event("event")?;
    let done = room.redact(&target, args.str("reason"), Some(args.txn()?)).await?;
    Ok(json!({ "room_id": room.room_id(), "event_id": done.event_id, "redacted": target }))
}

async fn send_file(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let path = args.path(args.need("path")?, true)?;
    let size = std::fs::metadata(&path)?;
    if !size.is_file() || size.len() > MAX_FILE {
        return Err(OpError::invalid(format!("{} is not a file of at most 200 MiB", path.display())));
    }
    let data = tokio::fs::read(&path).await?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let bytes = UInt::try_from(size.len()).ok();
    let info = match mime.type_().as_str() {
        "image" => AttachmentInfo::Image(BaseImageInfo { size: bytes, ..Default::default() }),
        "video" => AttachmentInfo::Video(BaseVideoInfo { size: bytes, ..Default::default() }),
        "audio" => AttachmentInfo::Audio(BaseAudioInfo { size: bytes, ..Default::default() }),
        _ => AttachmentInfo::File(BaseFileInfo { size: bytes }),
    };
    let mut config = AttachmentConfig::new()
        .txn_id(args.txn()?)
        .info(info)
        .caption(args.str("caption").map(TextMessageEventContent::markdown))
        .reply(relation(args)?);
    let mentioned = args.users("mention")?;
    if !mentioned.is_empty() {
        config = config.mentions(Some(Mentions::with_user_ids(mentioned)));
    }
    let sent = room.send_attachment(name.clone(), &mime, data, config).await?;
    Ok(json!({
        "room_id": room.room_id(), "event_id": sent.event_id, "filename": name,
        "mime": mime.to_string(), "size": size.len(),
    }))
}

/// The last part of a name someone else chose, safe to use as a file name here.
fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last.chars().filter(|c| !c.is_control()).take(120).collect();
    let clean = clean.trim_start_matches('.').trim();
    if clean.is_empty() { "file".into() } else { clean.into() }
}

async fn download(host: &Arc<Host>, s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let mut event = fetch(&room, &args.need_event("event")?).await?;
    let nothing = || OpError::invalid("this event has no file attached");
    let message: RoomMessageEventContent = serde_json::from_value(event["content"].take()).map_err(|_| nothing())?;
    let (name, source) = match message.msgtype {
        MessageType::Image(m) => (m.filename().to_owned(), m.source),
        MessageType::File(m) => (m.filename().to_owned(), m.source),
        MessageType::Audio(m) => (m.filename().to_owned(), m.source),
        MessageType::Video(m) => (m.filename().to_owned(), m.source),
        _ => return Err(nothing()),
    };
    let path = match args.str("path") {
        Some(path) if Path::new(path).is_dir() => Path::new(path).join(safe_name(&name)),
        Some(path) => PathBuf::from(path),
        None => {
            let folder = match args.policy["root"].as_str() {
                Some(root) => PathBuf::from(root),
                None => host.data_dir.join("downloads"),
            };
            std::fs::create_dir_all(&folder)?;
            folder.join(safe_name(&name))
        }
    };
    let path = args.path(&path.to_string_lossy(), false)?;
    let request = MediaRequestParameters { source, format: MediaFormat::File };
    let data = s.client.media().get_media_content(&request, false).await?;
    write_new(&path, &data, args.flag("overwrite"))?;
    Ok(json!({ "path": path, "filename": name, "size": data.len() }))
}

fn write_new(path: &Path, data: &[u8], overwrite: bool) -> Result<(), OpError> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut options = std::fs::OpenOptions::new();
    options.write(true).mode(0o600);
    if overwrite {
        // Never through a link to somewhere else.
        if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(OpError::new("denied", format!("{} is a link", path.display())));
        }
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = options.open(path).map_err(|e| {
        let error = OpError::new("io", format!("{}: {e}", path.display()));
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            error.hint("choose another `path` or set `overwrite`")
        } else {
            error
        }
    })?;
    Ok(file.write_all(data)?)
}

async fn read(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let event = match args.event("event")? {
        Some(event) => event,
        None => {
            let mut options = MessagesOptions::backward();
            options.limit = UInt::from(1u8);
            let page = room.messages(options).await?;
            let newest = page.chunk.first().and_then(|e| e.event_id().map(ToOwned::to_owned));
            newest.ok_or_else(|| OpError::new("not_found", "the room has no events"))?
        }
    };
    let receipts = Receipts::new().fully_read_marker(event.clone());
    let receipts = if args.flag("private") {
        receipts.private_read_receipt(event.clone())
    } else {
        receipts.public_read_receipt(event.clone())
    };
    room.send_multiple_receipts(receipts).await?;
    Ok(json!({ "room_id": room.room_id(), "read_up_to": event }))
}

async fn create(s: &Session, args: &Args<'_>) -> OpResult {
    args.unrestricted()?;
    let invite = args.users("invite")?;
    let direct = args.flag("direct");
    if direct && let [target] = invite.as_slice()
        && let Some(room) = s.client.get_dm_room(target)
    {
        return Ok(json!({ "room": summary(s, &room).await, "existing": true }));
    }
    let public = args.flag("public");
    // Anyone can join a public room, so encrypting it would only cost its history.
    let encrypted = !public && !args.flag("unencrypted");
    let mut request = assign!(create_room::v3::Request::new(), {
        name: args.str("name").map(ToOwned::to_owned),
        topic: args.str("topic").map(ToOwned::to_owned),
        invite, is_direct: direct,
        preset: Some(match (public, direct) {
            (true, _) => create_room::v3::RoomPreset::PublicChat,
            (_, true) => create_room::v3::RoomPreset::TrustedPrivateChat,
            _ => create_room::v3::RoomPreset::PrivateChat,
        }),
    });
    if encrypted {
        let content = RoomEncryptionEventContent::with_recommended_defaults();
        request.initial_state = vec![InitialStateEvent::with_empty_state_key(content).to_raw_any()];
    }
    let room = s.client.create_room(request).await?;
    // The state of the new room arrives with the next sync; answer with what is known already.
    Ok(json!({ "room_id": room.room_id(), "encrypted": encrypted, "direct": direct, "existing": false }))
}

async fn join(s: &Session, args: &Args<'_>) -> OpResult {
    args.unrestricted()?;
    let name = args.need("room")?;
    let room = match <&RoomOrAliasId>::try_from(name) {
        Ok(id) => s.client.join_room_by_id_or_alias(id, &[]).await?,
        // An invitation can be accepted by the name it shows.
        Err(_) => {
            let room = args.room(s)?;
            room.join().await?;
            room
        }
    };
    Ok(json!({ "room_id": room.room_id(), "state": "joined" }))
}

async fn set_room(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    // An empty topic is a wish to clear it, which `str` would drop.
    let (name, topic) = (args.args["name"].as_str(), args.args["topic"].as_str());
    if name.is_none() && topic.is_none() {
        return Err(OpError::invalid("give `name`, `topic` or both"));
    }
    if let Some(name) = name {
        room.set_name(name.to_owned()).await?;
    }
    if let Some(topic) = topic {
        room.set_room_topic(topic).await?;
    }
    Ok(json!({ "room_id": room.room_id(), "name": name, "topic": topic }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_file_name_cannot_leave_the_folder() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("..\\..\\boot.ini"), "boot.ini");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("a\n\u{1b}b.txt"), "ab.txt");
        assert_eq!(safe_name(".."), "file");
    }

    #[test]
    fn a_room_policy_hides_events_from_other_rooms() {
        let request = json!({ "policy": { "rooms": ["!a:hs"] } });
        assert!(visible(&request, &json!({ "room_id": "!a:hs" })));
        assert!(!visible(&request, &json!({ "room_id": "!b:hs" })));
        assert!(visible(&json!({}), &json!({ "room_id": "!b:hs" })));
        assert!(!visible(&json!({ "args": { "room": "!a:hs" } }), &json!({ "room_id": "!b:hs" })));
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let base = std::env::temp_dir().join(format!("vena-ffi-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(base.join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("secret"), root.join("link")).unwrap();
        let policy = json!({ "root": root });
        let args = Args { args: &Value::Null, policy: &policy };
        let path = |p: PathBuf, existing| args.path(&p.to_string_lossy(), existing);
        assert!(path(root.join("new.txt"), false).is_ok());
        assert_eq!(path(root.join("../secret"), true).unwrap_err().code, "denied");
        assert_eq!(path(root.join("link"), true).unwrap_err().code, "denied");
        assert_eq!(path(base.join("new.txt"), false).unwrap_err().code, "denied");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn existing_files_are_not_replaced_unasked() {
        let path = std::env::temp_dir().join(format!("vena-ffi-new-{}", std::process::id()));
        write_new(&path, b"one", false).unwrap();
        assert!(write_new(&path, b"two", false).is_err());
        write_new(&path, b"two", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        std::fs::remove_file(&path).unwrap();
    }
}
