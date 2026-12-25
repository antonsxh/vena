//! Opens the encrypted messages of a page, side by side, once their keys are there, and each of them
//! only once: when the server hands out exactly the same again, its text is still known. Who sent it
//! is judged anew at every reading, and whatever the server adds is taken from its new answer.
//! A page can be opened ahead as far as its keys are here, see `Reader::warm`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
};

use futures_util::{StreamExt, stream};
use matrix_sdk::{
    Room, SqliteCryptoStore,
    deserialized_responses::{DecryptedRoomEvent, EncryptionInfo, TimelineEvent},
    ruma::{
        UserId,
        events::{
            AnySyncMessageLikeEvent, AnySyncTimelineEvent, AnyTimelineEvent, SyncMessageLikeEvent,
        },
        serde::Raw,
    },
};
use matrix_sdk_base::crypto::{
    store::CryptoStore,
    types::events::room::encrypted::{EncryptedEvent, RoomEventEncryptionScheme},
};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::ops::AT_ONCE;

/// How many threads open messages at a time. The databases have as many connections.
const SIDE_BY_SIDE: usize = 4;
/// How many bytes of messages are remembered, sealed and open: a few thousand of them.
const REMEMBERED: usize = 4 * 1024 * 1024;

/// A message that was opened before.
struct Known {
    /// The event as the server sent it, without what it adds.
    sealed: String,
    /// The opened event, without what the server adds.
    open: String,
}

/// The messages opened last, in memory only.
#[derive(Default)]
struct Memory {
    messages: HashMap<String, Known>,
    /// The oldest first.
    order: VecDeque<String>,
    size: usize,
}

impl Memory {
    fn put(&mut self, id: String, message: Known) {
        let size = |id: &str, m: &Known| 2 * id.len() + m.sealed.len() + m.open.len();
        self.size += size(&id, &message);
        match self.messages.insert(id.clone(), message) {
            Some(old) => self.size -= size(&id, &old),
            None => self.order.push_back(id),
        }
        while self.size > REMEMBERED {
            let Some(oldest) = self.order.pop_front() else { break };
            if let Some(old) = self.messages.remove(&oldest) {
                self.size -= size(&oldest, &old);
            }
        }
    }

    /// The opened event, if exactly this was opened before.
    fn get(&self, id: &str, sealed: &str) -> Option<&str> {
        self.messages.get(id).filter(|m| m.sealed == sealed).map(|m| m.open.as_str())
    }
}

/// What it takes to open an encrypted event: a key, and who claims to have sent it.
#[derive(PartialEq, Eq, Hash, Clone)]
struct Lock {
    session: String,
    sender: String,
}

/// An encrypted event, taken apart.
struct Locked {
    id: String,
    lock: Lock,
    /// All of it but what the server adds. Nothing for an event that brings others along, such as
    /// its newest edit: those want to be opened as well, so the SDK does it every time.
    sealed: Option<String>,
    /// What the server adds: the age, for example, which is another one in every answer.
    added: Value,
}

impl Locked {
    fn new(mut event: Value) -> Option<Self> {
        if event["type"] != "m.room.encrypted" || event.get("state_key").is_some() {
            return None;
        }
        let text = |path: &str| event.pointer(path).and_then(Value::as_str).map(ToOwned::to_owned);
        let lock = Lock { session: text("/content/session_id")?, sender: text("/sender")? };
        let id = text("/event_id")?;
        let fields = event.as_object_mut()?;
        fields.remove("age");
        let added = fields.remove("unsigned").unwrap_or_else(|| json!({}));
        let alone = added.is_object()
            && ["m.relations", "redacted_because"].iter().all(|key| added.get(key).is_none());
        Some(Self { id, lock, sealed: alone.then(|| event.to_string()), added })
    }

    /// The event as opening it would give it, if it was opened before and its key is still there.
    fn again(&self, memory: &Memory, info: Option<&Arc<EncryptionInfo>>) -> Option<TimelineEvent> {
        let open = memory.get(&self.id, self.sealed.as_ref()?)?;
        let mut event: Value = serde_json::from_str(open).ok()?;
        event["unsigned"] = self.added.clone();
        let event = DecryptedRoomEvent {
            event: Raw::new(&event).ok()?.cast_unchecked(),
            encryption_info: info?.clone(),
            unsigned_encryption_info: None,
        };
        Some(TimelineEvent::from_decrypted(event, None))
    }
}

/// A page taken apart: the events that are JSON, and of each what it takes to open it if it is
/// encrypted.
fn take_apart(page: &[Raw<AnyTimelineEvent>]) -> (Vec<Raw<AnyTimelineEvent>>, Vec<Option<Locked>>) {
    page.iter()
        .filter_map(|raw| Some((raw, raw.deserialize_as_unchecked::<Value>().ok()?)))
        .map(|(raw, value)| (raw.clone(), Locked::new(value)))
        .unzip()
}

/// What `ask` says of each key the messages need. A page has many messages for each key, so asking
/// for the keys first costs next to nothing.
async fn per_key<T, F: Future<Output = Option<T>>>(
    locked: &[Option<Locked>],
    ask: impl Fn(Lock) -> F,
) -> HashMap<Lock, Option<T>> {
    let mut keys = HashMap::new();
    for Locked { lock, .. } in locked.iter().flatten() {
        if !keys.contains_key(lock) {
            keys.insert(lock.clone(), ask(lock.clone()).await);
        }
    }
    keys
}

/// Which message of its key an event is, counted from the first one.
fn message_index(raw: &Raw<AnyTimelineEvent>) -> Option<u32> {
    let event = raw.deserialize_as_unchecked::<EncryptedEvent>().ok()?;
    match event.content.scheme {
        RoomEventEncryptionScheme::MegolmV1AesSha2(content) => {
            Some(content.ciphertext.message_index())
        }
        _ => None,
    }
}

/// Whether a key that begins at `first` opens the message at `index`. Trying one that does not
/// would make the SDK ask the backup and other devices for an earlier one.
fn reaches(first: Option<u32>, index: Option<u32>) -> bool {
    matches!((first, index), (Some(first), Some(index)) if first <= index)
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

/// Opens pages, and remembers what it opened.
pub struct Reader {
    /// The store the SDK keeps its keys in, to see how far back one goes without trying it.
    keys: SqliteCryptoStore,
    memory: Mutex<Memory>,
}

impl Reader {
    pub fn new(keys: SqliteCryptoStore) -> Self {
        Self { keys, memory: Mutex::default() }
    }

    /// The events as `Room::messages` would give them, in order, without those that are not JSON.
    pub async fn open(&self, room: &Room, page: &[Raw<AnyTimelineEvent>]) -> Vec<TimelineEvent> {
        let (events, locked) = take_apart(page);

        let keys = per_key(&locked, |lock| async move {
            let sender = <&UserId>::try_from(lock.sender.as_str()).ok()?;
            room.get_encryption_info(&lock.session, sender).await
        })
        .await;
        let missing = keys.iter().filter(|(_, info)| info.is_none());
        let asked: HashSet<String> = missing.map(|(lock, _)| lock.session.clone()).collect();
        fetch_keys(room, asked.clone()).await;

        let known: Vec<Option<TimelineEvent>> = {
            let memory = self.memory();
            let again = |locked: &Locked| locked.again(&memory, keys.get(&locked.lock)?.as_ref());
            locked.iter().map(|locked| again(locked.as_ref()?)).collect()
        };
        let new = events.iter().zip(&known).filter(|(_, known)| known.is_none());
        let new: Vec<Raw<AnyTimelineEvent>> = new.map(|(raw, _)| raw.clone()).collect();
        let mut new = open_all(room, &new).await.into_iter();
        let mut out: Vec<TimelineEvent> =
            known.into_iter().filter_map(|known| known.or_else(|| new.next())).collect();

        // A key we have may begin after the message, where the one in the backup goes further back.
        let closed = |event: &TimelineEvent, locked: &Option<Locked>| {
            let locked = locked.as_ref().filter(|_| event.encryption_info().is_none())?;
            Some(locked.lock.session.clone()).filter(|session| !asked.contains(session))
        };
        let closed: Vec<Option<String>> =
            out.iter().zip(&locked).map(|(event, locked)| closed(event, locked)).collect();
        let fetched = fetch_keys(room, closed.iter().flatten().cloned().collect()).await;
        for (at, session) in closed.iter().enumerate() {
            if session.as_ref().is_some_and(|session| fetched.contains(session)) {
                out[at] = open(room, events[at].clone()).await;
            }
        }

        self.remember(&out, locked);
        out
    }

    /// Opens what can be opened with the keys there are, for `open` to find it done. For a page
    /// that is there before the sync is: it asks nobody for a key, as the sync may bring it, and
    /// what it cannot open it leaves to `open`.
    pub async fn warm(&self, room: &Room, page: &[Raw<AnyTimelineEvent>]) {
        let (events, mut locked) = take_apart(page);
        {
            let memory = self.memory();
            for slot in &mut locked {
                // What brings others along is opened anew every time, and so not worth it here.
                slot.take_if(|locked| {
                    let sealed = locked.sealed.as_ref();
                    sealed.is_none_or(|sealed| memory.get(&locked.id, sealed).is_some())
                });
            }
        }
        let first = per_key(&locked, |lock| async move {
            let key = self.keys.get_inbound_group_session(room.room_id(), &lock.session).await;
            Some(key.ok()??.first_known_index())
        })
        .await;
        let (ready, locked): (Vec<_>, Vec<_>) = events
            .into_iter()
            .zip(locked)
            .filter(|(raw, locked)| {
                let first = locked.as_ref().and_then(|locked| *first.get(&locked.lock)?);
                reaches(first, message_index(raw))
            })
            .unzip();
        let open = open_all(room, &ready).await;
        self.remember(&open, locked);
    }

    /// Keeps what was opened of the events in `out`, each beside what it was taken apart into.
    fn remember(&self, out: &[TimelineEvent], locked: Vec<Option<Locked>>) {
        let mut memory = self.memory();
        for (event, locked) in out.iter().zip(locked) {
            if event.encryption_info().is_some()
                && let Some(Locked { id, sealed: Some(sealed), .. }) = locked
                && memory.get(&id, &sealed).is_none()
                && let Ok(mut open) = event.raw().deserialize_as_unchecked::<Value>()
                && let Some(fields) = open.as_object_mut()
            {
                fields.remove("unsigned");
                memory.put(id, Known { sealed, open: open.to_string() });
            }
        }
    }

    fn memory(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;

    fn event(change: impl Fn(&mut Value)) -> Value {
        let mut event = json!({
            "type": "m.room.encrypted", "event_id": "$1", "sender": "@a:hs", "room_id": "!r:hs",
            "origin_server_ts": 5, "unsigned": { "age": 10 },
            "content": { "session_id": "S", "ciphertext": "sealed" },
        });
        change(&mut event);
        event
    }

    fn known(memory: &Memory, event: Value) -> bool {
        let locked = Locked::new(event).unwrap();
        locked.sealed.is_some_and(|sealed| memory.get(&locked.id, &sealed).is_some())
    }

    #[test]
    fn only_the_very_same_message_is_known_again() {
        let mut memory = Memory::default();
        let locked = Locked::new(event(|_| ())).unwrap();
        memory.put(locked.id, Known { sealed: locked.sealed.unwrap(), open: "{}".into() });
        assert!(known(&memory, event(|_| ())));
        assert!(known(&memory, event(|e| e["unsigned"]["age"] = json!(99))));
        for (path, value) in [
            ("/event_id", "$2"),
            ("/sender", "@b:hs"),
            ("/room_id", "!other:hs"),
            ("/content/ciphertext", "other"),
            ("/content/session_id", "T"),
        ] {
            assert!(!known(&memory, event(|e| *e.pointer_mut(path).unwrap() = json!(value))));
        }
        assert!(!known(&memory, event(|e| e["origin_server_ts"] = json!(6))));
        assert!(!known(&memory, event(|e| e["content"]["m.relates_to"] = json!({}))));
        // A newer edit, or a deletion, is something the server adds.
        let edit = json!({ "m.replace": { "type": "m.room.encrypted" } });
        assert!(!known(&memory, event(|e| e["unsigned"]["m.relations"] = edit.clone())));
        assert!(!known(&memory, event(|e| e["unsigned"]["redacted_because"] = json!({}))));
    }

    #[test]
    fn only_a_key_that_goes_back_far_enough_is_tried_ahead() {
        assert!(reaches(Some(0), Some(0)) && reaches(Some(2), Some(3)));
        assert!(!reaches(Some(3), Some(2)));
        assert!(!reaches(None, Some(2)) && !reaches(Some(0), None));
    }

    #[test]
    fn the_index_of_a_message_is_read_from_its_ciphertext() {
        // A Megolm message: version, index 5, one byte of text, its MAC and its signature.
        let mut message = vec![3, 0x08, 5, 0x12, 1, 0];
        message.extend([0; 8 + 64]);
        let ciphertext = base64::engine::general_purpose::STANDARD_NO_PAD.encode(message);
        let raw = event(|e| {
            e["content"] = json!({
                "algorithm": "m.megolm.v1.aes-sha2", "ciphertext": ciphertext,
                "session_id": "S", "sender_key": "A".repeat(43), "device_id": "D",
            });
        });
        let raw = Raw::new(&raw).unwrap().cast_unchecked();
        assert_eq!(message_index(&raw), Some(5));
    }

    #[test]
    fn state_and_open_messages_are_not_locked() {
        assert!(Locked::new(event(|e| e["state_key"] = json!(""))).is_none());
        assert!(Locked::new(event(|e| e["type"] = json!("m.room.message"))).is_none());
        // What is left of a deleted message has no key.
        assert!(Locked::new(event(|e| e["content"] = json!({}))).is_none());
    }

    #[test]
    fn memory_forgets_the_oldest_and_counts_right() {
        let mut memory = Memory::default();
        let known = |text: &str| Known { sealed: text.into(), open: "x".repeat(REMEMBERED / 4) };
        for n in 0..9 {
            memory.put(n.to_string(), known("a"));
        }
        memory.put("8".into(), known("b"));
        assert!(memory.get("0", "a").is_none() && memory.get("8", "a").is_none());
        assert!(memory.get("7", "a").is_some() && memory.get("8", "b").is_some());
        assert_eq!(memory.order.len(), memory.messages.len());
        assert!(memory.size <= REMEMBERED);
        let left = memory.messages.iter();
        let size = left.map(|(id, m)| 2 * id.len() + m.sealed.len() + m.open.len()).sum::<usize>();
        assert_eq!(memory.size, size);
    }
}
