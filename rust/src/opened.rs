//! Opens the encrypted messages of a page, side by side, once their keys are there.

use std::collections::HashSet;

use futures_util::{StreamExt, stream};
use matrix_sdk::{
    Room,
    deserialized_responses::TimelineEvent,
    ruma::{
        UserId,
        events::{
            AnySyncMessageLikeEvent, AnySyncTimelineEvent, AnyTimelineEvent, SyncMessageLikeEvent,
        },
        serde::Raw,
    },
};
use serde_json::Value;
use tokio::task::JoinSet;

use crate::ops::AT_ONCE;

/// How many threads open messages at a time. The databases have as many connections.
const SIDE_BY_SIDE: usize = 4;

/// What it takes to open an encrypted event: a key, and who claims to have sent it.
#[derive(PartialEq, Eq, Hash)]
struct Locked {
    session: String,
    sender: String,
}

impl Locked {
    fn new(event: &Value) -> Option<Self> {
        if event["type"] != "m.room.encrypted" || event.get("state_key").is_some() {
            return None;
        }
        let text = |path: &str| event.pointer(path).and_then(Value::as_str).map(ToOwned::to_owned);
        Some(Self { session: text("/content/session_id")?, sender: text("/sender")? })
    }
}

/// Opens one event with the keys there are. Without them it stays as it is, with the reason.
async fn open(room: &Room, raw: Raw<AnyTimelineEvent>) -> TimelineEvent {
    let encrypted = matches!(
        raw.deserialize_as::<AnySyncTimelineEvent>(),
        Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomEncrypted(
            SyncMessageLikeEvent::Original(_)
        )))
    );
    if encrypted && let Ok(event) = room.decrypt_event(raw.cast_ref_unchecked(), None).await {
        return event;
    }
    TimelineEvent::from_plaintext(raw.cast())
}

/// Opens many events, which is work for more than one processor. They keep their order.
async fn open_all(room: &Room, events: &[Raw<AnyTimelineEvent>]) -> Vec<TimelineEvent> {
    let share = events.len().div_ceil(SIDE_BY_SIDE).max(8);
    let mut tasks = JoinSet::new();
    for (at, share) in events.chunks(share).enumerate() {
        let (room, share) = (room.clone(), share.to_vec());
        tasks.spawn(async move {
            let mut out = Vec::with_capacity(share.len());
            for raw in share {
                out.push(open(&room, raw).await);
            }
            (at, out)
        });
    }
    let mut done = tasks.join_all().await;
    done.sort_by_key(|(at, _)| *at);
    done.into_iter().flat_map(|(_, events)| events).collect()
}

/// Fetches keys from the key backup, if there is one, and says which came. The SDK does that only
/// in the background, which would leave this answer unreadable and the next one fine.
pub async fn fetch_keys(room: &Room, sessions: HashSet<String>) -> HashSet<String> {
    let backups = room.client().encryption().backups();
    // Without the recovery key there is nothing to ask for.
    if sessions.is_empty() || !backups.are_enabled().await {
        return HashSet::new();
    }
    stream::iter(sessions)
        .map(|key| async {
            let found = backups.download_room_key(room.room_id(), &key).await.unwrap_or(false);
            found.then_some(key)
        })
        .buffer_unordered(AT_ONCE)
        .filter_map(std::future::ready)
        .collect()
        .await
}

/// The events as `Room::messages` would give them, in order, without those that are not JSON.
pub async fn open_page(room: &Room, events: &[Raw<AnyTimelineEvent>]) -> Vec<TimelineEvent> {
    let (events, locked): (Vec<Raw<AnyTimelineEvent>>, Vec<Option<Locked>>) = events
        .iter()
        .filter_map(|raw| Some((raw, raw.deserialize_as_unchecked::<Value>().ok()?)))
        .map(|(raw, value)| (raw.clone(), Locked::new(&value)))
        .unzip();

    // A page has many messages for each key, so asking for the keys first costs next to nothing.
    let needed: HashSet<&Locked> = locked.iter().flatten().collect();
    let mut asked = HashSet::new();
    for Locked { session, sender } in needed {
        let known = match <&UserId>::try_from(sender.as_str()) {
            Ok(sender) => room.get_encryption_info(session, sender).await.is_some(),
            Err(_) => false,
        };
        if !known {
            asked.insert(session.clone());
        }
    }
    fetch_keys(room, asked.clone()).await;
    let mut out = open_all(room, &events).await;

    // A key we have may begin after the message, where the one in the backup goes further back.
    let closed = |event: &TimelineEvent, locked: &Option<Locked>| {
        let locked = locked.as_ref().filter(|_| event.encryption_info().is_none())?;
        Some(locked.session.clone()).filter(|session| !asked.contains(session))
    };
    let closed: Vec<Option<String>> =
        out.iter().zip(&locked).map(|(event, locked)| closed(event, locked)).collect();
    let fetched = fetch_keys(room, closed.iter().flatten().cloned().collect()).await;
    for (at, session) in closed.iter().enumerate() {
        if session.as_ref().is_some_and(|session| fetched.contains(session)) {
            out[at] = open(room, events[at].clone()).await;
        }
    }
    out
}
