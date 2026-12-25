//! The operations: JSON arguments in, JSON data out. The Blood side names and documents them.
//!
//! `request` is `{"op", "args", "policy"}`. The policy narrows what a caller may touch and is
//! checked here, next to the effect: `rooms` lists the only rooms allowed, `root` is the only
//! folder files may be read from or written to.

use std::{
    cmp::Reverse,
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{StreamExt, future::join_all, stream};
use matrix_sdk::{
    AuthApi, Room, RoomMemberships, RoomState,
    attachment::{
        AttachmentConfig, AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo, BaseVideoInfo,
    },
    deserialized_responses::{RawSyncOrStrippedState, TimelineEvent},
    encryption::{CrossSigningResetAuthType, recovery::RecoveryState},
    media::{MediaFormat, MediaRequestParameters},
    room::{
        IncludeRelations, ListThreadsOptions, MessagesOptions, Receipts, RelationsOptions,
        edit::EditedContent,
        reply::{EnforceThread, Reply},
    },
    ruma::{
        EventId, OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedServerName, OwnedTransactionId,
        OwnedUserId, RoomAliasId, RoomId, RoomOrAliasId, UInt, UserId,
        api::client::{message::get_message_events, room::create_room, space::get_hierarchy, uiaa},
        assign,
        events::{
            InitialStateEvent, Mentions,
            reaction::ReactionEventContent,
            receipt::{ReceiptThread, ReceiptType},
            relation::{Annotation, RelationType},
            room::{
                MediaSource,
                encryption::RoomEncryptionEventContent,
                message::{
                    AddMentions, MessageType, ReplyWithinThread, RoomMessageEventContent,
                    TextMessageEventContent,
                },
            },
            space::child::SpaceChildEventContent,
        },
        room::RoomType,
        serde::Raw,
    },
    sliding_sync::Version,
};
use serde_json::{Value, json};
use tokio::{sync::broadcast, time::Instant};

use crate::{
    error::{OpError, OpResult},
    host::Host,
    opened::fetch_keys,
    packs,
    session::{Credentials, Session, room_name},
    timeline::{self, Item, Want},
    trust,
};

const MAX_LIMIT: u64 = 200;
/// How many questions of one operation go to the server side by side.
pub const AT_ONCE: usize = 8;
const MAX_FILE: u64 = 200 * 1024 * 1024;

/// Whether losing the answer leaves nothing to worry about: reads, and sends, whose transaction id
/// makes the homeserver recognise the second attempt.
pub fn repeatable(op: &str) -> bool {
    matches!(
        op,
        "status"
            | "rooms"
            | "room"
            | "members"
            | "messages"
            | "event"
            | "inbox"
            | "wait"
            | "send"
            | "edit"
            | "react"
            | "redact"
            | "send_file"
            | "send_sticker"
            | "packs"
            | "read"
            | "typing"
            | "devices"
            | "threads"
            | "pins"
            | "pin"
            | "unpin"
            | "profile"
            | "space"
            | "preview"
    )
}

/// Operations that send an event, and so carry a transaction id the homeserver deduplicates by.
pub fn is_send(op: &str) -> bool {
    matches!(
        op,
        "send"
            | "edit"
            | "react"
            | "unreact"
            | "redact"
            | "send_file"
            | "send_sticker"
            | "poll"
            | "vote"
            | "end_poll"
    )
}

pub struct Args<'a> {
    pub args: &'a Value,
    pub policy: &'a Value,
}

impl<'a> Args<'a> {
    pub fn str(&self, key: &str) -> Option<&'a str> {
        self.args[key].as_str().filter(|s| !s.is_empty())
    }

    pub fn need(&self, key: &str) -> Result<&'a str, OpError> {
        self.str(key).ok_or_else(|| OpError::invalid(format!("`{key}` is required")))
    }

    pub fn flag(&self, key: &str) -> bool {
        self.args[key].as_bool().unwrap_or(false)
    }

    fn limit(&self, default: u64) -> u64 {
        self.args["limit"].as_u64().unwrap_or(default).clamp(1, MAX_LIMIT)
    }

    /// How many messages the terminal client wants of the room it expects to open. It is no option
    /// of commands or tools, and a host that does not know it loses nothing.
    fn ahead(&self) -> Option<u64> {
        self.args["ahead"].as_u64().map(|limit| limit.clamp(1, MAX_LIMIT))
    }

    pub fn list(&self, key: &str) -> Vec<&'a str> {
        self.args[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
    }

    pub fn event(&self, key: &str) -> Result<Option<OwnedEventId>, OpError> {
        self.str(key)
            .map(|id| {
                OwnedEventId::try_from(id).map_err(|_| {
                    OpError::invalid(format!(
                        "`{key}`: `{id}` is not an event ID (they start with $)"
                    ))
                })
            })
            .transpose()
    }

    fn need_event(&self, key: &str) -> Result<OwnedEventId, OpError> {
        self.need(key)?;
        self.event(key)?.ok_or_else(|| OpError::invalid(format!("`{key}` is required")))
    }

    fn users(&self, key: &str) -> Result<Vec<OwnedUserId>, OpError> {
        self.list(key).into_iter().map(user).collect()
    }

    pub fn txn(&self) -> Result<OwnedTransactionId, OpError> {
        Ok(OwnedTransactionId::from(self.need("txn_id")?))
    }

    /// The room an operation names, within what the policy allows.
    pub fn room(&self, session: &Session) -> Result<Room, OpError> {
        self.find_room(session, self.need("room")?)
    }

    pub fn find_room(&self, session: &Session, name: &str) -> Result<Room, OpError> {
        resolve(session, self.policy, name)
    }

    /// Joining, creating and leaving change which rooms there are.
    pub fn unrestricted(&self) -> Result<(), OpError> {
        if self.policy["rooms"].is_array() {
            return Err(OpError::new("denied", "this server is limited to a fixed set of rooms"));
        }
        Ok(())
    }

    /// A path the policy allows. `existing` paths are resolved whole, new ones by their folder.
    pub fn path(&self, path: &str, existing: bool) -> Result<PathBuf, OpError> {
        let path = Path::new(path);
        if let Some(root) = self.policy["root"].as_str() {
            return within(Path::new(root), path, existing);
        }
        let fail = |e: std::io::Error| OpError::new("io", format!("{}: {e}", path.display()));
        let real = if existing {
            path.canonicalize().map_err(fail)?
        } else {
            let name = path.file_name().ok_or_else(|| OpError::invalid("`path` names no file"))?;
            let folder = path.parent().unwrap_or(Path::new("/"));
            folder.canonicalize().map_err(fail)?.join(name)
        };
        // Windows spells a canonical path `\\?\C:\...`, which many programs do not understand.
        Ok(dunce::simplified(&real).to_path_buf())
    }
}

/// The path without `.` and `..`, by its words alone, or nothing where a part of it could lead
/// somewhere else once it is put behind another folder.
fn plain(path: &Path) -> Option<PathBuf> {
    // Keep relative paths relative to the process's working directory, as canonicalize does.
    // Drive-relative and rooted paths without a drive have different rules on Windows.
    let mut out = if path.is_absolute() {
        PathBuf::new()
    } else if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_))) {
        return None;
    } else {
        std::env::current_dir().ok()?
    };
    for part in dunce::simplified(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            // `C:x` starts over at another drive, and `x:y` is a hidden stream of `x`.
            Component::Normal(name)
                if cfg!(windows) && name.to_string_lossy().contains(['/', '\\', ':']) =>
            {
                return None;
            }
            _ => out.push(part),
        }
    }
    out.is_absolute().then_some(out)
}

/// What comes after `root` in `path`, both of them plain, or nothing when it is elsewhere.
fn below(root: &Path, path: &Path) -> Option<PathBuf> {
    let same = |a: Component, b: Component| {
        let lower = |part: Component| part.as_os_str().to_string_lossy().to_lowercase();
        a == b || (cfg!(windows) && lower(a) == lower(b))
    };
    let mut parts = path.components();
    for part in root.components() {
        if !same(part, parts.next()?) {
            return None;
        }
    }
    Some(parts.as_path().to_owned())
}

/// `path` as it really is, if that is inside `root`. A path that is written as being elsewhere is
/// refused before anything asks the system about it: the answer would tell whether it exists, and
/// on Windows a path can name another computer, which would be asked with the user's credentials.
fn within(root: &Path, path: &Path, existing: bool) -> Result<PathBuf, OpError> {
    let denied =
        || OpError::new("denied", format!("{} is outside {}", path.display(), root.display()));
    let fail = |e: std::io::Error| OpError::new("io", format!("{}: {e}", path.display()));
    let wanted = plain(path).ok_or_else(denied)?;
    let real_root =
        root.canonicalize().map_err(|e| OpError::new("io", format!("{}: {e}", root.display())))?;
    // By the name it was given, or by the one it really has.
    let rest = plain(root)
        .and_then(|root| below(&root, &wanted))
        .or_else(|| below(dunce::simplified(&real_root), &wanted))
        .ok_or_else(denied)?;
    let mut parts: Vec<Component> = rest.components().collect();
    let name = if existing {
        None
    } else {
        Some(parts.pop().ok_or_else(|| OpError::invalid("`path` names no file"))?)
    };
    let mut real = real_root.clone();
    for part in parts {
        real.push(part);
        if real.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            // A link to nowhere is refused like one to somewhere else.
            real = real.canonicalize().map_err(|_| denied())?;
            if !real.starts_with(&real_root) {
                return Err(denied());
            }
        }
    }
    let mut real = real.canonicalize().map_err(fail)?;
    if !real.starts_with(&real_root) {
        return Err(denied());
    }
    real.extend(name);
    Ok(dunce::simplified(&real).to_path_buf())
}

pub fn room_allowed(policy: &Value, room_id: &str) -> bool {
    match policy["rooms"].as_array() {
        Some(rooms) => rooms.iter().any(|r| r == room_id),
        None => true,
    }
}

/// The room IDs among `ids` that a caller may know of.
fn allowed_only<'a>(policy: &Value, ids: &'a [String]) -> Vec<&'a str> {
    ids.iter().map(String::as_str).filter(|id| room_allowed(policy, id)).collect()
}

/// Whether a live event may reach the caller that asked for `request`.
pub fn visible(request: &Value, event: &Value) -> bool {
    if trust::strict(&request["policy"]) && event["proven"] == json!(false) {
        return false;
    }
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

fn outside(name: &str) -> OpError {
    OpError::new("denied", format!("`{name}` is outside the rooms this server may use"))
}

/// Which of the rooms, given as ID and name, are called `name`: exactly, or else but for upper and
/// lower case. Rooms the policy does not allow neither count nor show.
fn called(policy: &Value, rooms: &[(String, Option<String>)], name: &str) -> Vec<usize> {
    let find = |fits: &dyn Fn(&str) -> bool| -> Vec<usize> {
        let fits = |(id, called): &(String, Option<String>)| {
            room_allowed(policy, id) && called.as_deref().is_some_and(fits)
        };
        rooms.iter().enumerate().filter(|(_, room)| fits(room)).map(|(at, _)| at).collect()
    };
    let exact = find(&|called| called == name);
    if !exact.is_empty() {
        return exact;
    }
    let lower = name.to_lowercase();
    find(&|called| called.to_lowercase() == lower)
}

/// Finds a room by ID, alias, `@user` of a direct chat, or name, among those the policy allows.
/// Never guesses between two.
fn resolve(session: &Session, policy: &Value, name: &str) -> Result<Room, OpError> {
    let missing = || {
        OpError::new("not_found", format!("no room `{name}`"))
            .hint("`rooms` lists the rooms; join others by alias first")
    };
    if let Ok(id) = <&RoomId>::try_from(name) {
        // Without saying whether there is such a room.
        if !room_allowed(policy, name) {
            return Err(outside(name));
        }
        return session.client.get_room(id).ok_or_else(missing);
    }
    let allowed = |room: &Room| room_allowed(policy, room.room_id().as_str());
    let rooms: Vec<Room> = session.client.rooms().into_iter().filter(allowed).collect();
    if let Ok(alias) = <&RoomAliasId>::try_from(name) {
        let found = rooms.into_iter().find(|r| {
            r.canonical_alias().is_some_and(|a| a == alias)
                || r.alt_aliases().iter().any(|a| a == alias)
        });
        return found.ok_or_else(missing);
    }
    if name.starts_with('@') {
        return session.client.get_dm_rooms(&user(name)?).find(allowed).ok_or_else(|| {
            missing().hint("there is no direct chat with this user yet: `create` one with `direct`")
        });
    }
    let open: Vec<Room> = rooms.into_iter().filter(|r| r.state() != RoomState::Left).collect();
    let names: Vec<(String, Option<String>)> = open
        .iter()
        .map(|r| (r.room_id().to_string(), r.cached_display_name().map(|n| n.to_string())))
        .collect();
    let matches: Vec<&Room> = called(policy, &names, name).iter().map(|at| &open[*at]).collect();
    match matches.as_slice() {
        [] => Err(missing()),
        [room] => Ok((*room).clone()),
        many => Err(OpError::new("ambiguous", format!("{} rooms are called `{name}`", many.len()))
            .hint("use the room ID")
            .details(
                many.iter()
                    .map(|r| json!({ "room_id": r.room_id(), "topic": r.topic() }))
                    .collect(),
            )),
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
    let s = &*session;
    // Beside the first sync. `rooms` puts it right should the sync change which room comes first.
    if op == "rooms"
        && !s.is_ready()
        && let Some(limit) = args.ahead()
        && let Some(room) = guess(s, args.policy)
    {
        s.prefetch(room, limit);
    }
    let early = async { Ok(if op == "messages" { early_page(s, &args).await } else { None }) };
    let ((), early) = tokio::try_join!(s.ready(), early)?;
    // These go by what the SDK knows of the recovery key, which it may still be asking about.
    if matches!(op, "recover" | "create_recovery") {
        s.set_up().await;
    }
    match op {
        "rooms" => rooms(s, &args).await,
        "room" => room(s, &args).await,
        "members" => members(s, &args).await,
        "messages" => messages(s, &args, early).await,
        "event" => event(s, &args).await,
        "inbox" => inbox(s, &args).await,
        "wait" => wait(host, s, &args).await,
        "send" => send(s, &args).await,
        "edit" => edit(s, &args).await,
        "react" => react(s, &args).await,
        "redact" => redact(s, &args).await,
        "send_file" => send_file(s, &args).await,
        "packs" | "send_sticker" | "pack_create" | "pack_add" | "pack_remove" | "pack_delete"
        | "pack_enable" => packs::run(op, s, &args).await,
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
        "ban" => {
            let (room, target) = (args.room(s)?, user(args.need("user")?)?);
            room.ban_user(&target, args.str("reason")).await?;
            Ok(json!({ "room_id": room.room_id(), "banned": target }))
        }
        "unban" => {
            let (room, target) = (args.room(s)?, user(args.need("user")?)?);
            room.unban_user(&target, args.str("reason")).await?;
            Ok(json!({ "room_id": room.room_id(), "unbanned": target }))
        }
        "unreact" => unreact(s, &args).await,
        "pins" => pins(s, &args).await,
        "pin" | "unpin" => {
            let (room, target) = (args.room(s)?, args.need_event("event")?);
            let changed = if op == "pin" {
                room.pin_event(&target).await?
            } else {
                room.unpin_event(&target).await?
            };
            Ok(
                json!({ "room_id": room.room_id(), "event_id": target, "pinned": op == "pin", "changed": changed }),
            )
        }
        "threads" => threads(s, &args).await,
        "key_sharing" => {
            drop(session);
            key_sharing(host, &args).await
        }
        "trust" => accept_identity(s, &args).await,
        "devices" => devices(s, &args).await,
        "profile" => profile(s, &args).await,
        "set_profile" => {
            let name = args.need("name")?;
            s.client.account().set_display_name(Some(name)).await?;
            Ok(json!({ "user_id": s.me, "name": name }))
        }
        "set_avatar" => {
            let path = args.path(args.need("path")?, true)?;
            let mime = mime_guess::from_path(&path).first_or_octet_stream();
            if mime.type_() != "image" {
                return Err(OpError::invalid(format!("{} is not an image", path.display())));
            }
            let data = tokio::fs::read(&path).await?;
            let url = s.client.account().upload_avatar(&mime, data).await?;
            Ok(json!({ "user_id": s.me, "avatar_url": url }))
        }
        "space" => space(s, &args).await,
        "space_add" => {
            let (parent, child) = (args.find_room(s, args.need("space")?)?, args.room(s)?);
            if !parent.is_space() {
                return Err(OpError::invalid(format!("`{}` is not a space", args.need("space")?)));
            }
            let content = SpaceChildEventContent::new(child.route().await?);
            parent.send_state_event_for_key(child.room_id(), content).await?;
            Ok(json!({ "space_id": parent.room_id(), "room_id": child.room_id(), "added": true }))
        }
        "space_remove" => {
            let (parent, child) = (args.find_room(s, args.need("space")?)?, args.room(s)?);
            // A child without servers to reach it through is no child.
            parent
                .send_state_event_raw("m.space.child", child.room_id().as_str(), json!({}))
                .await?;
            Ok(json!({ "space_id": parent.room_id(), "room_id": child.room_id(), "added": false }))
        }
        "preview" => preview(s, &args).await,
        "verify_start" => {
            let target = user(args.str("user").unwrap_or(&s.me))?;
            s.flows.start(&s.client, &target, args.str("device"), args.flag("qr")).await
        }
        "verify_answer" => {
            let path = args.str("path").map(Path::new);
            s.flows.answer(args.need("flow")?, args.need("answer")?, path).await
        }
        "poll" => ask_poll(s, &args).await,
        "poll_results" => {
            let room = args.room(s)?;
            let id = args.need_event("event")?;
            let start = fetch(&room, &id, args.policy).await?;
            let poll = results(&room, &start, &s.me, args.policy).await?;
            Ok(json!({ "room_id": room.room_id(), "event_id": id, "poll": poll }))
        }
        "vote" => vote(s, &args).await,
        "end_poll" => {
            let (room, id) = (args.room(s)?, args.need_event("event")?);
            let start = fetch(&room, &id, args.policy).await?;
            let poll = results(&room, &start, &s.me, args.policy).await?;
            let content = json!({
                "m.relates_to": { "rel_type": "m.reference", "event_id": id },
                "org.matrix.msc3381.poll.end": {},
                "org.matrix.msc1767.text": "The poll has ended.",
            });
            send_raw(s, &room, "org.matrix.msc3381.poll.end", content, args.txn()?).await?;
            Ok(json!({ "room_id": room.room_id(), "event_id": id, "ended": true, "poll": poll }))
        }
        "sign_out" => sign_out(s, &args).await,
        "verify_list" => Ok(s.flows.list()),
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
        "create_recovery" => create_recovery(s, &args).await,
        _ => Err(OpError::invalid(format!("unknown operation `{op}`"))),
    }
}

async fn status(host: &Arc<Host>) -> OpResult {
    let Some(session) = host.session.read().await.clone() else {
        return Ok(json!({ "logged_in": false, "data_dir": host.data_dir }));
    };
    // A network failure is part of the answer here, not a reason to give none.
    let sync_error = session.ready().await.err();
    session.set_up().await;
    let encryption = session.client.encryption();
    let verified = match encryption.get_own_device().await {
        Ok(Some(device)) => device.is_cross_signed_by_owner(),
        _ => false,
    };
    let mut out = json!({
        "logged_in": sync_error.as_ref().is_none_or(|e| e.code != "not_logged_in"),
        "user_id": session.me,
        "device_id": session.client.device_id(),
        "homeserver": session.client.homeserver(),
        "synced": session.is_synced(),
        "sliding_sync": !matches!(session.client.sliding_sync_version(), Version::None),
        "sync_error": sync_error.map(|e| e.to_json()),
        "device_verified": verified,
        "key_sharing": if session.share_with_all { "all" } else { "signed" },
        "recovery": format!("{:?}", encryption.recovery().state()).to_lowercase(),
        "rooms_joined": session.client.joined_rooms().len(),
        "rooms_invited": session.client.invited_rooms().len(),
        "host_pid": std::process::id(),
        "data_dir": host.data_dir,
    });
    // Better learned here than from the first message that does not go out.
    if !verified && !session.share_with_all && out["logged_in"] == json!(true) {
        out["warning"] = OpError::device_not_verified().to_json();
    }
    Ok(out)
}

/// Decides whom room keys go to, and opens the account again so that it holds from now on.
async fn key_sharing(host: &Arc<Host>, args: &Args<'_>) -> OpResult {
    let with_all = match args.need("with")? {
        "all" => true,
        "signed" => false,
        _ => return Err(OpError::invalid("`with` is signed or all")),
    };
    let _one = host.auth.lock().await;
    let mut current = host.session.write().await;
    let old = current.take().ok_or_else(OpError::not_logged_in)?;
    let changed = Session::choose_sharing(&host.data_dir, with_all);
    old.stop().await;
    // Whoever is still sending with it finishes first: the encryption keys have one writer.
    for _ in 0..500 {
        if Arc::strong_count(&old) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(old);
    *current = Session::restore(&host.data_dir, host.events.clone()).await?;
    drop(current);
    changed?;
    status(host).await
}

/// Takes a person's present identity as theirs, after it has changed.
async fn accept_identity(s: &Session, args: &Args<'_>) -> OpResult {
    let target = user(args.need("user")?)?;
    if target.as_str() == s.me {
        return Err(OpError::invalid("your own devices are verified with `vena verify`"));
    }
    let store = |e: &dyn std::error::Error| OpError::new("internal", crate::error::chain(e));
    let identity = s.client.encryption().request_user_identity(&target).await?;
    let identity = identity
        .ok_or_else(|| OpError::new("not_found", format!("{target} has no encryption identity")))?;
    // Withdrawing takes the new identity as known, too.
    if identity.has_verification_violation() {
        identity.withdraw_verification().await.map_err(|e| store(&e))?;
    } else {
        identity.pin().await.map_err(|e| store(&e))?;
    }
    let key = identity.master_key().get_first_key().map(|key| key.to_base64());
    Ok(json!({ "user_id": target, "trusted": true, "identity_key": key }))
}

/// Makes the recovery key, and before that the identity it is for, where there is none.
async fn create_recovery(s: &Session, args: &Args<'_>) -> OpResult {
    let encryption = s.client.encryption();
    let recovery = encryption.recovery();
    let failed = |e: &dyn std::error::Error| {
        OpError::new("server", format!("no recovery key was created: {}", crate::error::chain(e)))
    };
    let me = user(&s.me)?;
    let password = |session: Option<String>| -> Result<uiaa::AuthData, OpError> {
        let password = args.str("password").ok_or_else(|| {
            OpError::new("password_required", "the server wants your password for this")
        })?;
        let user = uiaa::UserIdentifier::Matrix(uiaa::MatrixUserIdentifier::new(s.me.clone()));
        let mut password = uiaa::Password::new(user, password.to_owned());
        password.session = session;
        Ok(uiaa::AuthData::Password(password))
    };
    if args.flag("reset") {
        if let Some(handle) = recovery.reset_identity().await.map_err(|e| failed(&e))? {
            let auth = match handle.auth_type() {
                CrossSigningResetAuthType::Uiaa(_) => password(None),
                CrossSigningResetAuthType::OAuth(info) => Err(OpError::new(
                    "forbidden",
                    "the server wants you to approve this on its website first",
                )
                .hint(format!("open {} and then run this again", info.approval_url))),
            };
            let done = match auth {
                Ok(auth) => handle.reset(auth).await.map_err(|e| failed(&e)),
                Err(error) => Err(error),
            };
            if done.is_err() {
                handle.cancel().await;
            }
            done?;
        }
    } else {
        // Enabling again would replace the key that others may rely on.
        if recovery.state() != RecoveryState::Disabled {
            return Err(OpError::new("forbidden", "this account already has a recovery key")
                .hint("use it with `vena recover`; if it is lost, `vena create-recovery --reset` starts over"));
        }
        if encryption.request_user_identity(&me).await?.is_none()
            && let Err(error) = encryption.bootstrap_cross_signing(None).await
        {
            let Some(info) = error.as_uiaa_response() else { return Err(error.into()) };
            encryption.bootstrap_cross_signing(Some(password(info.session.clone())?)).await?;
        }
        // Without the keys that sign devices, the recovery key would unlock none.
        if !encryption.cross_signing_status().await.is_some_and(|status| status.is_complete()) {
            return Err(OpError::new(
                "device_not_verified",
                "this device does not have the account's signing keys, which a recovery key is for",
            )
            .hint("`vena verify` with another device of yours first, or create the key there. If there is none, `vena create-recovery --reset` starts over"));
        }
    }
    let key = recovery.enable().wait_for_backups_to_upload().await.map_err(|e| failed(&e))?;
    Ok(json!({ "recovery_key": key }))
}

async fn login(host: &Arc<Host>, args: &Args<'_>) -> OpResult {
    let _one = host.auth.lock().await;
    if let Some(session) = host.session.read().await.as_ref() {
        return Err(OpError::new(
            "already_logged_in",
            format!("already logged in as {}", session.me),
        )
        .hint("`vena logout` first, or log in beside it with `vena --account NAME login`"));
    }
    let credentials = if args.flag("oauth") {
        Credentials::OAuth { browser: args.flag("browser") }
    } else if args.flag("sso") {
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
    let session = Session::login(
        &host.data_dir,
        &homeserver,
        credentials,
        device,
        args.flag("classic_sync"),
        host.events.clone(),
    )
    .await?;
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

/// Unread notifications, and how many of them mention the reader. Over sliding sync servers leave
/// the counting to the client, and Synapse says 0 for every room.
fn unread(room: &Room) -> (u64, u64) {
    if matches!(room.client().sliding_sync_version(), Version::None) {
        let counts = room.unread_notification_counts();
        (counts.notification_count, counts.highlight_count)
    } else {
        (room.num_unread_notifications(), room.num_unread_mentions())
    }
}

async fn summary(s: &Session, room: &Room) -> Value {
    let (unread, mentions) = unread(room);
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
        "unread": unread,
        "mentions": mentions,
        "last_active": s.last_active(room.room_id().as_str()),
    })
}

/// Where a room stands in the list: invitations first, then rooms with news, and among those the
/// one spoken in last.
fn order(invited: bool, unread: u64, last_active: u64, name: &str) -> impl Ord + use<> {
    (!invited, unread == 0, Reverse(last_active), name.to_lowercase())
}

/// Of the joined rooms, each with what is unread, when it was last spoken in and its name, the one
/// that the list shows first.
fn first_listed<T>(rooms: impl Iterator<Item = (T, u64, u64, String)>) -> Option<T> {
    let first = rooms.min_by_key(|(_, unread, active, name)| order(false, *unread, *active, name));
    first.map(|(room, ..)| room)
}

/// The room most likely to be opened, by what is stored here.
fn guess(s: &Session, policy: &Value) -> Option<Room> {
    let rooms = s
        .client
        .joined_rooms()
        .into_iter()
        .filter(|room| !room.is_space() && room_allowed(policy, room.room_id().as_str()));
    first_listed(rooms.map(|room| {
        let unread = unread(&room).0;
        let active = s.last_active(room.room_id().as_str());
        let name = room.cached_display_name().map(|name| name.to_string()).unwrap_or_default();
        (room, unread, active, name)
    }))
}

async fn rooms(s: &Session, args: &Args<'_>) -> OpResult {
    let filter = args.str("filter").map(str::to_lowercase);
    let mut found = Vec::new();
    let parents = parents(s).await;
    for room in s.client.rooms() {
        let wanted = match room.state() {
            RoomState::Invited => true,
            RoomState::Joined => !args.flag("invites"),
            _ => false,
        };
        if !wanted || !room_allowed(args.policy, room.room_id().as_str()) {
            continue;
        }
        let mut summary = summary(s, &room).await;
        summary["spaces"] = json!(allowed_only(
            args.policy,
            parents.get(room.room_id().as_str()).map(Vec::as_slice).unwrap_or_default(),
        ));
        let unread = summary["unread"] != json!(0) || room.state() == RoomState::Invited;
        let named = |key: &str, text: &str| {
            summary[key].as_str().is_some_and(|value| value.to_lowercase().contains(text))
        };
        let matches = filter
            .as_ref()
            .is_none_or(|f| named("name", f) || named("alias", f) || named("topic", f));
        if matches && (unread || !args.flag("unread")) {
            found.push(summary);
        }
    }
    found.sort_by_cached_key(|room| {
        let number = |key: &str| room[key].as_u64().unwrap_or(0);
        let name = room["name"].as_str().unwrap_or("");
        order(room["state"] == "invited", number("unread"), number("last_active"), name)
    });
    if let Some(limit) = args.ahead() {
        let joined = |r: &&Value| r["state"] == "joined" && r["space"] == json!(false);
        let id = found.iter().find(joined).and_then(|room| room["room_id"].as_str());
        if let Some(room) = id.and_then(|id| resolve(s, args.policy, id).ok()) {
            s.prefetch(room, limit);
        }
    }
    let total = found.len();
    found.truncate(args.limit(100) as usize);
    Ok(json!({ "rooms": found, "total": total }))
}

/// The joined spaces each room is listed in, by room ID.
pub async fn parents(s: &Session) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for space in s.client.joined_space_rooms() {
        let children = space.get_state_events_static::<SpaceChildEventContent>().await;
        for child in children.unwrap_or_default() {
            let RawSyncOrStrippedState::Sync(raw) = child else { continue };
            let Ok(event) = raw.deserialize_as_unchecked::<Value>() else { continue };
            let listed = event["content"]["via"].as_array().is_some_and(|via| !via.is_empty());
            if let Some(id) = event["state_key"].as_str().filter(|_| listed) {
                out.entry(id.to_owned()).or_default().push(space.room_id().to_string());
            }
        }
    }
    out
}

/// The servers a room can be reached through, by what its space says. They are what joining a room
/// on another server needs.
fn servers_of(children: &[Value]) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    for child in children {
        let via = child["content"]["via"].as_array().into_iter().flatten();
        let via: Vec<String> =
            via.filter_map(Value::as_str).take(5).map(ToOwned::to_owned).collect();
        if let Some(id) = child["state_key"].as_str().filter(|_| !via.is_empty()) {
            out.insert(id.to_owned(), via);
        }
    }
    out
}

async fn space(s: &Session, args: &Args<'_>) -> OpResult {
    let name = args.need("room")?;
    // A space inside another one can be looked into without joining it.
    let (id, known) = match (<&RoomId>::try_from(name), resolve(s, args.policy, name)) {
        (_, Ok(room)) => (room.room_id().to_owned(), Some(room)),
        (Ok(id), Err(_)) => (id.to_owned(), None),
        (_, Err(error)) => return Err(error),
    };
    if !room_allowed(args.policy, id.as_str()) {
        return Err(outside(name));
    }
    let not_space = || OpError::invalid("this room is not a space");
    if known.as_ref().is_some_and(|room| !room.is_space()) {
        return Err(not_space());
    }
    let mut request = get_hierarchy::v1::Request::new(id.clone());
    request.max_depth = Some(UInt::from(1u8));
    // The space itself is one of the rooms the server counts.
    request.limit = UInt::try_from(args.limit(100) + 1).ok();
    let answer = s.client.send(request).await?;
    let own = answer.rooms.iter().find(|child| child.summary.room_id == id);
    let own =
        own.ok_or_else(|| OpError::new("not_found", "the server shows nothing of this space"))?;
    if own.summary.room_type != Some(RoomType::Space) {
        return Err(not_space());
    }
    let children: Vec<Value> =
        own.children_state.iter().filter_map(|c| c.deserialize_as_unchecked().ok()).collect();
    let servers = servers_of(&children);
    let mut rooms = Vec::new();
    for child in &answer.rooms {
        let room = &child.summary;
        if room.room_id == id || !room_allowed(args.policy, room.room_id.as_str()) {
            continue;
        }
        let state = s.client.get_room(&room.room_id).map(|r| r.state());
        rooms.push(json!({
            "room_id": room.room_id, "name": room.name, "topic": room.topic,
            "alias": room.canonical_alias, "members": room.num_joined_members,
            "space": room.room_type == Some(RoomType::Space),
            "joined": state == Some(RoomState::Joined), "invited": state == Some(RoomState::Invited),
            "via": servers.get(room.room_id.as_str()).cloned().unwrap_or_default(),
        }));
    }
    let title = match &known {
        Some(room) => room_name(room).await,
        None => own.summary.name.clone().unwrap_or_else(|| id.to_string()),
    };
    Ok(
        json!({ "space_id": id, "name": title, "rooms": rooms, "more": answer.next_batch.is_some() }),
    )
}

async fn threads(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let options = ListThreadsOptions {
        from: args.str("before").map(ToOwned::to_owned),
        limit: UInt::try_from(args.limit(20)).ok(),
        ..ListThreadsOptions::default()
    };
    let page = room.list_threads(options).await?;
    let mut left_out = 0;
    let roots = trust::sift(args.policy, readable(&room, &page.chunk).await, &mut left_out);
    // One at a time, because folding would drop the order of the last answers.
    let roots: Vec<Value> =
        roots.iter().filter_map(|r| timeline::fold(std::slice::from_ref(r), &s.me).pop()).collect();
    let out =
        json!({ "room_id": room.room_id(), "threads": roots, "before": page.prev_batch_token });
    Ok(with_left_out(args.policy, out, left_out))
}

async fn pins(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let ids = room.load_pinned_events().await?.unwrap_or_default();
    let mut left_out = 0;
    let mut messages = Vec::new();
    let wanted: Vec<OwnedEventId> =
        ids.iter().rev().take(args.limit(20) as usize).cloned().collect();
    let found = stream::iter(wanted)
        .map(|id| {
            let room = &room;
            async move { fetch(room, &id, &Value::Null).await }
        })
        .buffered(AT_ONCE);
    let found: Vec<Result<Value, OpError>> = found.collect().await;
    // A pin can outlive its message.
    for event in found.into_iter().flatten() {
        let event = trust::sift(args.policy, vec![event], &mut left_out);
        messages.extend(timeline::fold(&event, &s.me));
    }
    let out = json!({ "room_id": room.room_id(), "messages": messages, "total": ids.len() });
    Ok(with_left_out(args.policy, out, left_out))
}

pub async fn send_raw(
    s: &Session,
    room: &Room,
    kind: &str,
    content: Value,
    txn: OwnedTransactionId,
) -> Result<OwnedEventId, OpError> {
    // Reactions are never encrypted.
    if kind != "m.reaction" {
        s.before_sending(room).await;
    }
    Ok(room.send_raw(kind, content).with_transaction_id(&txn).await?.response.event_id)
}

async fn ask_poll(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let question = args.need("question")?;
    let answers = args.list("answer");
    if !(2..=20).contains(&answers.len()) || answers.iter().any(|a| a.trim().is_empty()) {
        return Err(OpError::invalid("a poll needs 2 to 20 answers"));
    }
    let max = args.args["max"].as_u64().unwrap_or(1).clamp(1, answers.len() as u64);
    let kind = if args.flag("secret") { "undisclosed" } else { "disclosed" };
    // For clients without polls, the whole of it as text.
    let mut text = question.to_owned();
    for (at, answer) in answers.iter().enumerate() {
        text.push_str(&format!("\n{}. {answer}", at + 1));
    }
    let choices: Vec<Value> = answers
        .iter()
        .enumerate()
        .map(
            |(at, answer)| json!({ "id": (at + 1).to_string(), "org.matrix.msc1767.text": answer }),
        )
        .collect();
    let content = json!({
        "org.matrix.msc3381.poll.start": {
            "question": { "org.matrix.msc1767.text": question, "body": question, "msgtype": "m.text" },
            "kind": format!("org.matrix.msc3381.poll.{kind}"), "max_selections": max, "answers": choices,
        },
        "org.matrix.msc1767.text": text,
    });
    let id = send_raw(s, &room, "org.matrix.msc3381.poll.start", content, args.txn()?).await?;
    Ok(json!({ "room_id": room.room_id(), "event_id": id }))
}

/// A poll with its votes, which the server keeps apart from it.
async fn results(room: &Room, start: &Value, me: &str, policy: &Value) -> OpResult {
    let id = start["event_id"].as_str().and_then(|id| OwnedEventId::try_from(id).ok());
    let not_poll = || OpError::invalid("this message is not a poll");
    let id = id.ok_or_else(not_poll)?;
    if timeline::tally(start, &[], me).is_none() {
        return Err(not_poll());
    }
    let mut related = Vec::new();
    let mut from = None;
    // A thousand votes, which is plenty for a chat and an end for a loop.
    for _ in 0..10 {
        let options = RelationsOptions {
            from: from.take(),
            limit: Some(UInt::from(100u8)),
            include_relations: IncludeRelations::RelationsOfType(RelationType::Reference),
            ..RelationsOptions::default()
        };
        let page = room.relations(id.clone(), options).await?;
        related.extend(readable(room, &page.chunk).await);
        from = page.next_batch_token;
        if from.is_none() {
            break;
        }
    }
    let mut left_out = 0;
    let related = trust::sift(policy, related, &mut left_out);
    let poll = timeline::tally(start, &related, me).ok_or_else(not_poll)?;
    Ok(with_left_out(policy, poll, left_out))
}

/// Adds the counts to the polls among `messages`.
async fn count_polls(room: &Room, messages: &mut [Value], me: &str, policy: &Value) {
    let polls = messages.iter_mut().filter(|m| m["type"] == "poll").rev().take(10);
    let counting = polls.map(|message| async move {
        let id = message["event_id"].as_str().and_then(|id| OwnedEventId::try_from(id).ok());
        let Some(id) = id else { return };
        if let Ok(start) = fetch(room, &id, policy).await
            && let Ok(poll) = results(room, &start, me, policy).await
        {
            message["poll"] = poll;
        }
    });
    join_all(counting).await;
}

async fn vote(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let id = args.need_event("event")?;
    let start = fetch(&room, &id, args.policy).await?;
    let poll = results(&room, &start, &s.me, args.policy).await?;
    if poll["ended"] == json!(true) {
        return Err(OpError::new("forbidden", "this poll has ended"));
    }
    let answers = poll["answers"].as_array().cloned().unwrap_or_default();
    let mut chosen = Vec::new();
    for choice in args.list("choice") {
        // By number as shown, by text, or by the ID other clients made up.
        let at = choice.parse::<usize>().ok().and_then(|n| answers.get(n.wrapping_sub(1)));
        let by_name = || answers.iter().find(|a| a["id"] == choice || a["text"] == choice);
        let found = at.or_else(by_name).ok_or_else(|| {
            OpError::invalid(format!("there is no answer `{choice}`")).details(json!(answers))
        })?;
        chosen.push(found["id"].clone());
    }
    let max = poll["max"].as_u64().unwrap_or(1);
    if chosen.len() as u64 > max {
        return Err(OpError::invalid(format!("this poll takes at most {max} answers")));
    }
    let content = json!({
        "m.relates_to": { "rel_type": "m.reference", "event_id": id },
        "org.matrix.msc3381.poll.response": { "answers": chosen },
    });
    send_raw(s, &room, "org.matrix.msc3381.poll.response", content, args.txn()?).await?;
    let poll = results(&room, &start, &s.me, args.policy).await?;
    Ok(json!({ "room_id": room.room_id(), "event_id": id, "poll": poll }))
}

/// Ends the sessions of other devices, which the server wants the password for.
async fn sign_out(s: &Session, args: &Args<'_>) -> OpResult {
    let ids: Vec<OwnedDeviceId> =
        args.list("device").into_iter().map(OwnedDeviceId::from).collect();
    if ids.is_empty() {
        return Err(OpError::invalid("`device` is required"));
    }
    if ids.iter().any(|id| s.client.device_id() == Some(id)) {
        return Err(OpError::invalid("this is the device you are using: `vena logout` ends it"));
    }
    let known = s.client.devices().await?.devices;
    if let Some(id) = ids.iter().find(|id| !known.iter().any(|d| d.device_id == **id)) {
        return Err(OpError::new("not_found", format!("you have no device `{id}`")));
    }
    if matches!(s.client.auth_api(), Some(AuthApi::OAuth(_))) {
        let page =
            s.client.oauth().server_metadata().await.ok().and_then(|m| m.account_management_uri);
        let error =
            OpError::new("forbidden", "this server signs devices out on its own website only");
        return Err(match page {
            Some(page) => error.hint(format!("open {page}")),
            None => error,
        });
    }
    if let Err(error) = s.client.delete_devices(&ids, None).await {
        let Some(info) = error.as_uiaa_response() else { return Err(error.into()) };
        let user = uiaa::UserIdentifier::Matrix(uiaa::MatrixUserIdentifier::new(s.me.clone()));
        let mut password = uiaa::Password::new(user, args.need("password")?.to_owned());
        password.session = info.session.clone();
        s.client.delete_devices(&ids, Some(uiaa::AuthData::Password(password))).await.map_err(
            |e| {
                if e.as_uiaa_response().is_some() {
                    OpError::new("forbidden", "the server did not accept this password")
                } else {
                    e.into()
                }
            },
        )?;
    }
    Ok(json!({ "signed_out": ids }))
}

async fn unreact(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let target = args.need_event("event")?;
    let options = RelationsOptions {
        limit: Some(UInt::from(100u8)),
        include_relations: IncludeRelations::RelationsOfType(RelationType::Annotation),
        ..RelationsOptions::default()
    };
    let page = room.relations(target.clone(), options).await?;
    let mut removed = Vec::new();
    for event in page.chunk.iter().filter_map(raw) {
        let Some(Item::Reaction { sender, key, event_id, .. }) = timeline::classify(&event, &s.me)
        else {
            continue;
        };
        if sender != s.me || args.str("key").is_some_and(|wanted| wanted != key) {
            continue;
        }
        let txn = OwnedTransactionId::from(format!("{}.{}", args.need("txn_id")?, removed.len()));
        if let Ok(id) = OwnedEventId::try_from(event_id) {
            room.redact(&id, None, Some(txn)).await?;
            removed.push(key);
        }
    }
    if removed.is_empty() {
        return Err(OpError::new("not_found", "you have no such reaction on this message"));
    }
    Ok(json!({ "room_id": room.room_id(), "event_id": target, "removed": removed }))
}

async fn devices(s: &Session, args: &Args<'_>) -> OpResult {
    let target = user(args.str("user").unwrap_or(&s.me))?;
    let own = target.as_str() == s.me;
    let encryption = s.client.encryption();
    let verified =
        encryption.request_user_identity(&target).await?.is_some_and(|i| i.is_verified());
    let keys = encryption.get_user_devices(&target).await?;
    let mut out = Vec::new();
    if own {
        // The server also knows devices without encryption, and when each was last used.
        for device in s.client.devices().await?.devices {
            let key = keys.get(&device.device_id);
            out.push(json!({
                "device_id": device.device_id, "name": device.display_name,
                "last_seen": device.last_seen_ts, "last_ip": device.last_seen_ip,
                "encryption": key.is_some(),
                "verified": key.is_some_and(|k| k.is_cross_signed_by_owner()),
                "current": s.client.device_id() == Some(&device.device_id),
            }));
        }
    } else {
        for key in keys.devices() {
            out.push(json!({
                "device_id": key.device_id(), "name": key.display_name(), "encryption": true,
                "verified": key.is_cross_signed_by_owner(),
            }));
        }
    }
    Ok(json!({ "user_id": target, "user_verified": verified, "devices": out }))
}

async fn profile(s: &Session, args: &Args<'_>) -> OpResult {
    let target = user(args.str("user").unwrap_or(&s.me))?;
    let profile = s.client.account().fetch_user_profile_of(&target).await?;
    let field = |name: &str| profile.get(name).cloned();
    Ok(
        json!({ "user_id": target, "name": field("displayname"), "avatar_url": field("avatar_url") }),
    )
}

/// An image as rows of RGB pixels, small enough to draw in a terminal.
async fn preview(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let event = fetch(&room, &args.need_event("event")?, args.policy).await?;
    let not_image = || OpError::invalid("this message has no image");
    let source = match sticker(&event) {
        Some((_, source)) => source,
        None => match attachment(event)? {
            MessageType::Image(image) => {
                let thumbnail = image.info.and_then(|info| info.thumbnail_source);
                thumbnail.unwrap_or(image.source)
            }
            _ => return Err(not_image()),
        },
    };
    let request = MediaRequestParameters { source, format: MediaFormat::File };
    let data = s.client.media().get_media_content(&request, true).await?;
    let side = |key: &str| args.args[key].as_u64().unwrap_or(60).clamp(2, 2000) as u32;
    let (width, height) = (side("width"), side("height"));
    let format = args.str("format").unwrap_or("rgb").to_owned();
    let size = |key: &str| args.args[key].as_u64().map(|v| v.clamp(1, 200) as u32);
    let cell = size("cell_width").zip(size("cell_height"));
    // Decoding is work for a thread that may take its time.
    let work = move || crate::picture::render(&data, width, height, &format, cell);
    let picture = tokio::task::spawn_blocking(work).await;
    picture.map_err(|_| OpError::new("internal", "the image decoder panicked"))?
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
            let has =
                |key: &str, f: &str| m[key].as_str().is_some_and(|v| v.to_lowercase().contains(f));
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

/// Tells a strict caller how much it does not see, so that nothing goes missing in silence.
fn with_left_out(policy: &Value, mut out: Value, left_out: u64) -> Value {
    if trust::strict(policy) {
        out["left_out"] = json!(left_out);
    }
    out
}

/// The events as JSON, in order, marked by `trust`. Missing keys are fetched from the key backup first.
async fn readable(room: &Room, events: &[TimelineEvent]) -> Vec<Value> {
    let locked = |event: &TimelineEvent| {
        let value = raw(event).filter(|v| v["type"] == "m.room.encrypted")?;
        value["content"]["session_id"].as_str().map(ToOwned::to_owned)
    };
    let events: Vec<TimelineEvent> = events.iter().filter(|e| raw(e).is_some()).cloned().collect();
    let fetched = fetch_keys(room, events.iter().filter_map(locked).collect()).await;
    let out: Vec<TimelineEvent> = stream::iter(events)
        .map(|event| async {
            if locked(&event).is_some_and(|key| fetched.contains(&key))
                && let Ok(open) = room.decrypt_event(event.raw().cast_ref_unchecked(), None).await
            {
                return open;
            }
            event
        })
        .buffered(AT_ONCE)
        .collect()
        .await;
    trust::mark(room, &out).await
}

/// One event from the server, decrypted if at all possible.
async fn fetch(room: &Room, id: &EventId, policy: &Value) -> Result<Value, OpError> {
    let event = room.event(id, None).await?;
    let value = readable(room, std::slice::from_ref(&event)).await.pop();
    let value = value.ok_or_else(|| OpError::new("internal", "the event is not valid JSON"))?;
    trust::allow(policy, value)
}

/// A page of the history of a room, newest first, as the server has it.
pub type Page = get_message_events::v3::Response;

pub async fn page(room: &Room, limit: u64, from: Option<String>) -> matrix_sdk::HttpResult<Page> {
    let mut request = get_message_events::v3::Request::backward(room.room_id().to_owned());
    request.from = from;
    request.limit = UInt::try_from(limit.max(20)).unwrap_or_default();
    room.client().send(request).await
}

/// What `messages` asks the server first, asked while a process that has just started still syncs.
/// What the keys here can open is opened right away, the rest after the sync, with the keys it
/// brought. Whatever does not work out here is left to `messages`, which looks for the room again
/// and reports what is wrong.
async fn early_page(s: &Session, args: &Args<'_>) -> Option<(OwnedRoomId, Page)> {
    if s.is_ready() || args.str("thread").is_some() {
        return None;
    }
    let room = args.room(s).ok()?;
    let page = page(&room, args.limit(30), args.str("before").map(ToOwned::to_owned)).await.ok()?;
    s.reader.warm(&room, &page.chunk).await;
    Some((room.room_id().to_owned(), page))
}

/// Messages up to `limit`, oldest first, and the token for the ones before them. The first page may
/// be there already.
async fn history(
    s: &Session,
    room: &Room,
    limit: u64,
    before: Option<&str>,
    early: Option<Page>,
    policy: &Value,
    left_out: &mut u64,
) -> Result<(Vec<Value>, Option<String>), OpError> {
    let (events, from) = events_back(s, room, limit, before, early, policy, left_out).await?;
    Ok((timeline::fold(&events, &s.me), from))
}

/// The events that make up `limit` messages, oldest first, and the token for the ones before them.
async fn events_back(
    s: &Session,
    room: &Room,
    limit: u64,
    before: Option<&str>,
    mut early: Option<Page>,
    policy: &Value,
    left_out: &mut u64,
) -> Result<(Vec<Value>, Option<String>), OpError> {
    let mut from = before.map(ToOwned::to_owned);
    // Newest first, the way the server pages backwards.
    let mut events: Vec<Value> = Vec::new();
    // Rooms full of joins and reactions need several pages for a few messages, but not endless ones.
    for _ in 0..8 {
        let page = match early.take() {
            Some(page) => page,
            None => page(room, limit, from.take()).await?,
        };
        let open = s.reader.open(room, &page.chunk).await;
        events.extend(trust::sift(policy, trust::mark(room, &open).await, left_out));
        from = page.end.filter(|_| !page.chunk.is_empty());
        let count = events
            .iter()
            .filter(|e| matches!(timeline::classify(e, &s.me), Some(Item::Message(_))))
            .count();
        if from.is_none() || count as u64 >= limit {
            break;
        }
    }
    events.reverse();
    Ok((events, from))
}

async fn messages(s: &Session, args: &Args<'_>, early: Option<(OwnedRoomId, Page)>) -> OpResult {
    let room = args.room(s)?;
    let limit = args.limit(30);
    let mut left_out = 0;
    let (mut messages, next) = match args.event("thread")? {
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
                events.push(fetch(&room, &root, &Value::Null).await?);
            }
            events.reverse();
            let events = trust::sift(args.policy, events, &mut left_out);
            (timeline::fold(&events, &s.me), page.next_batch_token)
        }
        None => {
            let before = args.str("before");
            let early = match early.filter(|(id, _)| id == room.room_id()) {
                Some((_, page)) => Some(page),
                // Judged and sifted below like any page, as of now.
                None if args.flag("ahead") && before.is_none() => {
                    s.ahead.take(room.room_id(), limit).await
                }
                None => None,
            };
            history(s, &room, limit, before, early, args.policy, &mut left_out).await?
        }
    };
    count_polls(&room, &mut messages, &s.me, args.policy).await;
    let out = json!({
        "room_id": room.room_id(), "room_name": room_name(&room).await,
        "messages": messages, "before": next,
    });
    Ok(with_left_out(args.policy, out, left_out))
}

async fn event(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let whole = fetch(&room, &args.need_event("event")?, &Value::Null).await?;
    let left_out = u64::from(whole.get(trust::EDIT_MARK).is_some());
    let event = trust::allow(args.policy, whole)?;
    let message = timeline::fold(std::slice::from_ref(&event), &s.me).pop();
    let raw = trust::raw(args.policy, event);
    let out = json!({ "room_id": room.room_id(), "message": message, "raw": raw });
    Ok(with_left_out(args.policy, out, left_out))
}

/// What `inbox` says about one room.
async fn unread_in(s: &Session, room: &Room, me: &UserId, args: &Args<'_>) -> OpResult {
    let per_room = args.limit(20);
    let (unread, mentions) = unread(room);
    let mut read = Vec::new();
    for kind in [ReceiptType::Read, ReceiptType::ReadPrivate] {
        let receipt = room.load_user_receipt(kind, &ReceiptThread::Unthreaded, me).await?;
        read.extend(receipt.map(|(id, _)| id.to_string()));
    }
    let mut left_out = 0;
    let (mut messages, _) =
        history(s, room, per_room, None, None, args.policy, &mut left_out).await?;
    let last_read = messages.iter().rposition(|m| {
        m["own"] == json!(true) || read.iter().any(|id| m["event_id"] == id.as_str())
    });
    let complete = last_read.is_some();
    if let Some(at) = last_read {
        messages.drain(..=at);
    }
    let extra = messages.len().saturating_sub(per_room as usize);
    messages.drain(..extra);
    let entry = json!({
        "room_id": room.room_id(), "name": room_name(room).await,
        "unread": unread, "mentions": mentions,
        "messages": messages, "more": extra > 0 || !complete,
    });
    Ok(with_left_out(args.policy, entry, left_out))
}

async fn inbox(s: &Session, args: &Args<'_>) -> OpResult {
    let me = user(&s.me)?;
    let rooms = s.client.joined_rooms().into_iter().filter(|room| {
        let (unread, mentions) = unread(room);
        let wanted = if args.flag("mentions") { mentions } else { unread };
        room_allowed(args.policy, room.room_id().as_str())
            && (wanted > 0 || room.is_marked_unread())
    });
    let entries: Vec<OpResult> = stream::iter(rooms.collect::<Vec<Room>>())
        .map(|room| {
            let me = &me;
            async move { unread_in(s, &room, me, args).await }
        })
        .buffered(AT_ONCE)
        .collect()
        .await;
    let out = entries.into_iter().collect::<Result<Vec<Value>, OpError>>()?;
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

/// The first message after `cursor` that `fits`, or nothing when `cursor` is not there. `all` is
/// everything there is, where the cursor is found even if the caller must not see it. The answer
/// comes from `shown`, which is made of nothing else than what the caller may see.
fn next_after<'a>(
    all: &[Value],
    shown: &'a [Value],
    cursor: &str,
    fits: impl Fn(&Value) -> bool,
    left_out: &mut u64,
) -> Option<Option<&'a Value>> {
    let at = all.iter().position(|m| m["event_id"] == cursor)?;
    for message in &all[at + 1..] {
        let found = shown.iter().find(|m| m["event_id"] == message["event_id"]);
        if let Some(found) = found.filter(|m| fits(m)) {
            return Some(Some(found));
        }
        // It would have been the answer to a caller who sees everything.
        *left_out += u64::from(fits(message));
    }
    Some(None)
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
    // What arrived before this process started is no answer to a question asked now. It may still be
    // on its way to those who follow all events.
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let late = || OpError::new("timeout", format!("no matching message within {seconds} s"));
    let mut closing = host.closing.subscribe();
    tokio::select! {
        told = tokio::time::timeout_at(deadline, s.told()) => told.map_err(|_| late())?,
        _ = closing.wait_for(|closing| *closing) => return Err(OpError::closing()),
    }
    // Subscribe before looking back, so that nothing falls between the two.
    let mut events = host.events.subscribe();
    let mut left_out = 0;
    if let Some(after) = args.event("after")? {
        let room = room.ok_or_else(|| OpError::invalid("`after` needs `room`"))?;
        // Read whole, because `after` may itself be a message that is left out.
        let (events, _) =
            events_back(s, &room, MAX_LIMIT, None, None, &Value::Null, &mut 0).await?;
        let all = timeline::fold(&events, &s.me);
        let sifted = trust::strict(args.policy)
            .then(|| timeline::fold(&trust::sift(args.policy, events, &mut 0), &s.me));
        let shown = sifted.as_ref().unwrap_or(&all);
        let room_id = room.room_id().as_str();
        let fits = |message: &Value| want.matches(room_id, message);
        let Some(found) = next_after(&all, shown, after.as_str(), fits, &mut left_out) else {
            return Err(OpError::new(
                "not_found",
                format!("`{after}` is not among the last {MAX_LIMIT} messages"),
            )
            .hint("read `messages` and pass the newest event ID"));
        };
        if let Some(found) = found {
            return Ok(
                json!({ "room_id": room_id, "room_name": room_name(&room).await, "message": found }),
            );
        }
    }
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
                return Err(match left_out {
                    0 => late(),
                    n => late().hint(format!("{n} messages of unverified senders were left out")),
                });
            }
        };
        let room_id = event["room_id"].as_str().unwrap_or_default();
        if event["type"] == "message"
            && room_allowed(args.policy, room_id)
            && want.matches(room_id, &event["message"])
        {
            if !visible(&json!({ "policy": args.policy }), &event) {
                left_out += 1;
                continue;
            }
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
        (other, _) => {
            return Err(OpError::invalid(format!("`format` is markdown or plain, not `{other}`")));
        }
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
    packs::add_emoji(s, &room, args, &mut content).await?;
    let mentioned = args.users("mention")?;
    if let Some(reply) = relation(args)? {
        content = room.make_reply_event(content.into(), reply).await.map_err(related)?;
    }
    if !mentioned.is_empty() {
        content = content.add_mentions(Mentions::with_user_ids(mentioned));
    }
    s.before_sending(&room).await;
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
    s.before_sending(&room).await;
    let sent = room.send(content).with_transaction_id(args.txn()?).await?;
    Ok(json!({ "room_id": room.room_id(), "event_id": sent.response.event_id, "edited": target }))
}

async fn react(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let target = args.need_event("event")?;
    let key = args.need("key")?.to_owned();
    if args.flag("custom") {
        let content = packs::reaction(s, &room, args, &target).await?;
        let id = send_raw(s, &room, "m.reaction", content, args.txn()?).await?;
        return Ok(json!({ "room_id": room.room_id(), "event_id": id, "target": target }));
    }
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
        return Err(OpError::invalid(format!(
            "{} is not a file of at most 200 MiB",
            path.display()
        )));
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
    s.before_sending(&room).await;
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
    if clean.is_empty() {
        "file".into()
    } else if cfg!(windows) {
        windows_name(clean)
    } else {
        clean.into()
    }
}

/// A name Windows takes for a plain file: `a:b` would be a hidden stream of `a`, and `con.txt` the
/// console.
fn windows_name(name: &str) -> String {
    let name = name.replace(['<', '>', ':', '"', '|', '?', '*'], "_");
    let name = name.trim_end_matches(['.', ' ']);
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = |device| {
        stem.strip_prefix(device).is_some_and(|n| {
            matches!(n.chars().collect::<Vec<_>>()[..], ['0'..='9' | '¹' | '²' | '³'])
        })
    };
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || numbered("COM")
        || numbered("LPT");
    if device || name.is_empty() { format!("_{name}") } else { name.into() }
}

/// The name and the picture of a sticker, or nothing when the event is none.
fn sticker(event: &Value) -> Option<(String, MediaSource)> {
    if event["type"] != "m.sticker" {
        return None;
    }
    let content = &event["content"];
    // Encrypted by some clients, although packs are not.
    let source = if content["file"].is_object() {
        json!({ "file": content["file"] })
    } else {
        json!({ "url": content["url"] })
    };
    let mime = content["info"]["mimetype"].as_str().unwrap_or_default();
    let ending = mime_guess::get_mime_extensions_str(mime).and_then(|all| all.first());
    let name = content["body"].as_str().filter(|b| !b.is_empty()).unwrap_or("sticker");
    let name = ending.map_or(name.to_owned(), |ending| format!("{name}.{ending}"));
    Some((name, serde_json::from_value(source).ok()?))
}

fn attachment(mut event: Value) -> Result<MessageType, OpError> {
    if trust::is_sealed(&event) {
        return Err(OpError::invalid("this message cannot be decrypted"));
    }
    serde_json::from_value::<RoomMessageEventContent>(event["content"].take())
        .map(|message| message.msgtype)
        .map_err(|_| OpError::invalid("this event has no file attached"))
}

/// Where to save a file called `name`: in the folder or as the file that `path` names, or in the
/// usual folder.
fn save_as(args: &Args<'_>, name: &str, data_dir: &Path) -> Result<PathBuf, OpError> {
    let Some(path) = args.str("path") else {
        let folder = match args.policy["root"].as_str() {
            Some(root) => PathBuf::from(root),
            None => data_dir.join("downloads"),
        };
        std::fs::create_dir_all(&folder)?;
        return args.path(&folder.join(name).to_string_lossy(), false);
    };
    // Whether it is a folder is asked only of what may be looked at.
    match args.path(path, true) {
        Ok(folder) if folder.is_dir() => args.path(&folder.join(name).to_string_lossy(), false),
        Err(error) if error.code == "denied" => Err(error),
        _ => args.path(path, false),
    }
}

async fn download(host: &Arc<Host>, s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let event = fetch(&room, &args.need_event("event")?, args.policy).await?;
    let (name, source) = match sticker(&event) {
        Some(found) => found,
        None => match attachment(event)? {
            MessageType::Image(m) => (m.filename().to_owned(), m.source),
            MessageType::File(m) => (m.filename().to_owned(), m.source),
            MessageType::Audio(m) => (m.filename().to_owned(), m.source),
            MessageType::Video(m) => (m.filename().to_owned(), m.source),
            _ => return Err(OpError::invalid("this event has no file attached")),
        },
    };
    let path = save_as(args, &safe_name(&name), &host.data_dir)?;
    let request = MediaRequestParameters { source, format: MediaFormat::File };
    let data = s.client.media().get_media_content(&request, false).await?;
    write_new(&path, &data, args.flag("overwrite"))?;
    Ok(json!({ "path": path, "filename": name, "size": data.len() }))
}

fn write_new(path: &Path, data: &[u8], overwrite: bool) -> Result<(), OpError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    crate::platform::private(options.write(true));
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
    if direct
        && let [target] = invite.as_slice()
        && let Some(room) = s.client.get_dm_room(target)
    {
        return Ok(json!({ "room": summary(s, &room).await, "existing": true }));
    }
    let public = args.flag("public");
    // Anyone can join a public room, so encrypting it would only cost its history.
    let is_space = args.flag("space");
    let encrypted = !public && !is_space && !args.flag("unencrypted");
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
    if is_space {
        let content =
            assign!(create_room::v3::CreationContent::new(), { room_type: Some(RoomType::Space) });
        request.creation_content = Raw::new(&content).ok();
    }
    if encrypted {
        let content = RoomEncryptionEventContent::with_recommended_defaults();
        request.initial_state = vec![InitialStateEvent::with_empty_state_key(content).to_raw_any()];
    }
    let room = s.client.create_room(request).await?;
    // The state of the new room arrives with the next sync; answer with what is known already.
    Ok(
        json!({ "room_id": room.room_id(), "encrypted": encrypted, "direct": direct, "space": is_space, "existing": false }),
    )
}

async fn join(s: &Session, args: &Args<'_>) -> OpResult {
    args.unrestricted()?;
    let name = args.need("room")?;
    let room = match <&RoomOrAliasId>::try_from(name) {
        Ok(id) => {
            let mut servers = Vec::new();
            for name in args.list("via") {
                servers.push(OwnedServerName::try_from(name).map_err(|_| {
                    OpError::invalid(format!("`via`: `{name}` is not a server name"))
                })?);
            }
            s.client.join_room_by_id_or_alias(id, &servers).await?
        }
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
    fn the_room_guessed_is_the_one_listed_first() {
        let guess = |rooms: &[(&'static str, u64, u64)]| {
            first_listed(rooms.iter().map(|&(name, unread, at)| (name, unread, at, name.into())))
        };
        assert_eq!(guess(&[]), None);
        assert_eq!(guess(&[("a", 0, 9), ("b", 1, 1)]), Some("b"), "news come first");
        assert_eq!(guess(&[("a", 1, 1), ("b", 2, 5)]), Some("b"), "then the latest");
        assert_eq!(guess(&[("b", 0, 5), ("A", 0, 5)]), Some("A"), "then the name");
        assert!(order(true, 0, 0, "z") < order(false, 9, 9, "a"), "invitations lead the list");
    }

    #[test]
    fn a_remote_file_name_cannot_leave_the_folder() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("..\\..\\boot.ini"), "boot.ini");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("a\n\u{1b}b.txt"), "ab.txt");
        assert_eq!(safe_name(".."), "file");
    }

    #[test]
    fn a_remote_file_name_is_no_device_or_stream() {
        assert_eq!(windows_name("notes.txt"), "notes.txt");
        assert_eq!(windows_name("a.txt:evil.exe"), "a.txt_evil.exe");
        assert_eq!(windows_name("con.txt"), "_con.txt");
        assert_eq!(windows_name("Com1"), "_Com1");
        assert_eq!(windows_name("NUL .log"), "_NUL .log");
        assert_eq!(windows_name("complete.txt"), "complete.txt");
        assert_eq!(windows_name("trailing. . "), "trailing");
    }

    #[test]
    fn a_sticker_has_a_name_and_a_picture() {
        let event = json!({ "type": "m.sticker", "content": {
            "body": "A cat", "url": "mxc://hs/1", "info": { "mimetype": "image/png" } } });
        let (name, source) = sticker(&event).unwrap();
        assert_eq!(name, "A cat.png");
        assert!(matches!(source, MediaSource::Plain(_)));
        assert!(sticker(&json!({ "type": "m.sticker", "content": {} })).is_none());
        assert!(sticker(&json!({ "type": "m.room.message" })).is_none());
    }

    #[test]
    fn a_room_policy_hides_events_from_other_rooms() {
        let request = json!({ "policy": { "rooms": ["!a:hs"] } });
        assert!(visible(&request, &json!({ "room_id": "!a:hs" })));
        assert!(!visible(&request, &json!({ "room_id": "!b:hs" })));
        assert!(visible(&json!({}), &json!({ "room_id": "!b:hs" })));
        assert!(!visible(&json!({ "args": { "room": "!a:hs" } }), &json!({ "room_id": "!b:hs" })));
        let strict = json!({ "policy": { "verified": true } });
        assert!(!visible(&strict, &json!({ "room_id": "!a:hs", "proven": false })));
        assert!(visible(&strict, &json!({ "room_id": "!a:hs", "proven": true })));
    }

    #[test]
    fn a_name_is_looked_for_only_among_the_rooms_allowed() {
        let room = |id: &str, name: &str| (id.to_owned(), Some(name.to_owned()));
        let rooms = [
            room("!a:hs", "Team"),
            room("!b:hs", "Team"),
            room("!c:hs", "team"),
            room("!d:hs", "Other"),
            ("!e:hs".to_owned(), None),
        ];
        let limited = |ids: &[&str]| json!({ "rooms": ids });
        assert_eq!(called(&json!({}), &rooms, "Team"), [0, 1]);
        // A namesake elsewhere does not make the name ambiguous, nor does it show.
        assert_eq!(called(&limited(&["!b:hs"]), &rooms, "Team"), [1]);
        assert_eq!(called(&limited(&["!a:hs", "!b:hs", "!d:hs"]), &rooms, "Team"), [0, 1]);
        // It does not take the place of one that is spelled differently, either.
        assert_eq!(called(&limited(&["!c:hs"]), &rooms, "Team"), [2]);
        assert!(called(&limited(&["!d:hs"]), &rooms, "Team").is_empty());
        assert!(called(&limited(&[]), &rooms, "Team").is_empty());
        let spaces = ["!a:hs".to_owned(), "!s:hs".to_owned()];
        assert_eq!(allowed_only(&limited(&["!a:hs"]), &spaces), ["!a:hs"]);
        assert_eq!(allowed_only(&json!({}), &spaces), ["!a:hs", "!s:hs"]);
    }

    #[test]
    fn waiting_after_a_message_goes_by_what_the_caller_may_see() {
        let policy = json!({ "verified": true });
        let message = |id: &str, body: &str| {
            json!({ "type": "m.room.message", "event_id": id, "sender": "@a:hs",
                "origin_server_ts": 1, "content": { "msgtype": "m.text", "body": body } })
        };
        let doubtful = |mut event: Value| {
            event[trust::MARK] = json!("not_encrypted");
            event
        };
        let mut change = message("$edit", "* forged");
        change["content"]["m.new_content"] = json!({ "body": "forged" });
        change["content"]["m.relates_to"] = json!({ "rel_type": "m.replace", "event_id": "$2" });
        let reaction = json!({ "type": "m.reaction", "event_id": "$r", "sender": "@b:hs",
            "content": { "m.relates_to": { "rel_type": "m.annotation", "event_id": "$2",
                "key": "forged" } } });
        let events = vec![
            doubtful(message("$0", "clear")),
            doubtful(message("$1", "clear too")),
            message("$2", "good"),
            doubtful(change),
            doubtful(reaction),
        ];
        let all = timeline::fold(&events, "@me:hs");
        let shown = timeline::fold(&trust::sift(&policy, events, &mut 0), "@me:hs");
        let ask = |shown, cursor: &str, text: &str| {
            let mut left_out = 0;
            let fits = |m: &Value| m["body"].as_str().unwrap().contains(text);
            let found = next_after(&all, shown, cursor, fits, &mut left_out);
            (found.map(|m| m.cloned()), left_out)
        };
        // The cursor may be one of the messages left out. The answer is as `messages` shows it,
        // without the edit and the reaction that nobody vouches for.
        let good = json!({ "event_id": "$2", "sender": "@a:hs", "ts": 1, "type": "text",
            "body": "good" });
        assert_eq!(ask(&shown, "$0", ""), (Some(Some(good)), 1));
        assert_eq!(ask(&shown, "$1", "forged"), (Some(None), 1));
        assert_eq!(ask(&shown, "$2", ""), (Some(None), 0));
        assert_eq!(ask(&shown, "$gone", ""), (None, 0));
        let (found, left_out) = ask(&all, "$1", "");
        let found = found.flatten().unwrap();
        assert_eq!((&found["body"], left_out), (&json!("forged"), 0));
        assert_eq!(found["reactions"], json!({ "forged": 1 }));
    }

    #[test]
    fn a_space_says_through_which_servers_its_rooms_are_reached() {
        let children = [
            json!({ "state_key": "!a:hs", "content": { "via": ["hs", 7, "other"] } }),
            json!({ "state_key": "!gone:hs", "content": {} }),
            json!({ "content": { "via": ["hs"] } }),
        ];
        let servers = servers_of(&children);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers["!a:hs"], ["hs", "other"]);
    }

    #[test]
    fn relative_file_limits_and_paths_still_work() {
        let root = Path::new("src");
        let path = Path::new("./src/ops.rs");
        let real = dunce::canonicalize(path).unwrap();
        assert_eq!(within(root, path, true).unwrap(), real);
        assert_eq!(within(root, path, false).unwrap(), real);
        assert_eq!(within(root, Path::new("src/../Cargo.toml"), true).unwrap_err().code, "denied");
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let base = std::env::temp_dir().join(format!("vena-ffi-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(base.join("secret"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("secret"), root.join("link")).unwrap();
        let policy = json!({ "root": root });
        let args = Args { args: &Value::Null, policy: &policy };
        let path = |p: PathBuf, existing| args.path(&p.to_string_lossy(), existing);
        assert!(path(root.join("new.txt"), false).is_ok());
        assert_eq!(path(root.join("../secret"), true).unwrap_err().code, "denied");
        #[cfg(unix)]
        assert_eq!(path(root.join("link"), true).unwrap_err().code, "denied");
        assert_eq!(path(base.join("new.txt"), false).unwrap_err().code, "denied");

        // What is elsewhere gets the same answer whether or not it is there.
        for existing in [true, false] {
            for (there, missing) in [
                (base.join("secret"), base.join("nothing")),
                (root.join("../secret"), root.join("../nothing")),
                (base.join("secret/x"), base.join("nothing/x")),
                (base.clone(), base.join("nothing/nothing")),
                (base.join("root/../secret"), base.join("rooted")),
            ] {
                let answer = |p: PathBuf| {
                    let error = path(p.clone(), existing).unwrap_err();
                    (error.code, error.message.replacen(&*p.to_string_lossy(), "PATH", 1))
                };
                assert_eq!(answer(there.clone()), answer(missing));
                assert_eq!(answer(there).0, "denied");
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(base.join("nothing"), root.join("dangling")).unwrap();
            symlink(&base, root.join("out")).unwrap();
            for link in ["dangling", "out", "out/secret", "out/nothing", "out/no/thing"] {
                assert_eq!(path(root.join(link), true).unwrap_err().code, "denied", "{link}");
            }
            for link in ["out/secret", "out/nothing", "dangling/x"] {
                assert_eq!(path(root.join(link), false).unwrap_err().code, "denied", "{link}");
            }
        }
        #[cfg(windows)]
        for elsewhere in [
            r"\\127.0.0.1\share\x",
            r"//127.0.0.1/share/x",
            r"\\?\UNC\127.0.0.1\share\x",
            r"\\.\pipe\x",
            r"Z:\x",
        ] {
            for existing in [true, false] {
                assert_eq!(path(elsewhere.into(), existing).unwrap_err().code, "denied");
            }
        }

        // What is inside works by every name the folder has, and what is missing there may be said.
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.txt"), "x").unwrap();
        let real = dunce::canonicalize(&root).unwrap();
        assert_eq!(path(root.join("sub/a.txt"), true).unwrap(), real.join("sub/a.txt"));
        assert_eq!(path(real.join("sub/a.txt"), true).unwrap(), real.join("sub/a.txt"));
        assert_eq!(path(root.join("sub/./../sub/b.txt"), false).unwrap(), real.join("sub/b.txt"));
        assert_eq!(path(root.join("nothing"), true).unwrap_err().code, "io");
        assert_eq!(path(root.join("nothing/x"), false).unwrap_err().code, "io");
        assert_eq!(path(root.clone(), true).unwrap(), real);
        assert_eq!(path(root.clone(), false).unwrap_err().code, "invalid_args");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(root.join("sub"), root.join("inner")).unwrap();
            assert_eq!(path(root.join("inner/a.txt"), true).unwrap(), real.join("sub/a.txt"));
            symlink(&root, base.join("alias")).unwrap();
            let policy = json!({ "root": base.join("alias") });
            let args = Args { args: &Value::Null, policy: &policy };
            let ok = args.path(&base.join("alias/sub/a.txt").to_string_lossy(), true);
            assert_eq!(ok.unwrap(), real.join("sub/a.txt"));
        }

        // Downloads go by the same rules.
        let save = |to: Option<PathBuf>| {
            let given = json!({ "path": to });
            let args = Args { args: &given, policy: &policy };
            save_as(&args, "f.txt", &base)
        };
        assert_eq!(save(None).unwrap(), real.join("f.txt"));
        assert_eq!(save(Some(root.clone())).unwrap(), real.join("f.txt"));
        assert_eq!(save(Some(root.join("sub"))).unwrap(), real.join("sub/f.txt"));
        assert_eq!(save(Some(root.join("sub/new"))).unwrap(), real.join("sub/new"));
        for elsewhere in [base.clone(), base.join("secret"), base.join("nothing")] {
            assert_eq!(save(Some(elsewhere)).unwrap_err().code, "denied");
        }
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
