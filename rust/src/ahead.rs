//! The page of the room that is likely to be opened next, asked for and opened while the start
//! sync still runs, so that `messages` can answer without waiting for the server. It is used only
//! if it holds all that sync has brought of its room since it was asked for.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use matrix_sdk::{
    Room,
    ruma::{OwnedEventId, OwnedRoomId, RoomId},
    sync::RoomUpdates,
};
use tokio::{task::JoinHandle, time::Instant};

use crate::{
    error::OpError,
    opened::Reader,
    ops::{self, Page},
};

/// How old a page may be when it is used. What changes a room without an event in its timeline,
/// such as what the server alone knows of it, must not be missed for longer.
const KEPT: Duration = Duration::from_secs(60);

/// What sync brought of the room since its page was asked for.
#[derive(Default)]
struct Seen {
    events: HashSet<OwnedEventId>,
    /// Sync may have passed over some.
    gap: bool,
}

impl Seen {
    fn note(&mut self, limited: bool, events: impl Iterator<Item = Option<OwnedEventId>>) {
        self.gap |= limited;
        for event in events {
            match event {
                Some(id) => {
                    self.events.insert(id);
                }
                // Nobody could tell whether the page holds it.
                None => self.gap = true,
            }
        }
    }

    /// Whether a page of this age with these events still shows all of the room that is known here.
    fn covered(&self, age: Duration, page: &HashSet<OwnedEventId>) -> bool {
        !self.gap && age < KEPT && self.events.is_subset(page)
    }
}

/// A task that ends when nobody wants its page any more.
struct Fetch(JoinHandle<Option<Page>>);

impl Drop for Fetch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Prefetch {
    serial: u64,
    room: OwnedRoomId,
    limit: u64,
    asked: Instant,
    seen: Seen,
    /// Gone once somebody waits for the page. Until that one has it, `seen` goes on growing.
    fetch: Option<Fetch>,
}

#[derive(Default)]
struct Slot {
    latest: Option<Prefetch>,
    started: u64,
    closed: bool,
}

/// Keeps the latest prefetch of a session.
#[derive(Default)]
pub struct Ahead(Mutex<Slot>);

impl Ahead {
    /// Asks for the latest page of `room` and opens it: what the keys here can open at once, the
    /// rest when `ready`, which is when those that sync brings are here. The same page is not asked
    /// for again while it may still serve.
    pub fn start(
        &self,
        room: Room,
        limit: u64,
        reader: Arc<Reader>,
        ready: impl Future<Output = Result<(), OpError>> + Send + 'static,
    ) {
        let mut slot = self.slot();
        let same = |p: &Prefetch| p.room == room.room_id() && p.limit == limit && !p.seen.gap;
        if slot.closed || slot.latest.as_ref().is_some_and(same) {
            return;
        }
        slot.started += 1;
        // Noted from here on, before the request can have reached the server.
        slot.latest = Some(Prefetch {
            serial: slot.started,
            room: room.room_id().to_owned(),
            limit,
            asked: Instant::now(),
            seen: Seen::default(),
            fetch: Some(Fetch(tokio::spawn(async move {
                let page = ops::page(&room, limit, None).await.ok()?;
                // What is opened here is remembered, so that opening it again costs little.
                reader.warm(&room, &page.chunk).await;
                ready.await.ok()?;
                reader.open(&room, &page.chunk).await;
                Some(page)
            }))),
        });
    }

    /// The page asked for ahead, if it is of this room and still shows all there is. It is waited
    /// for rather than asked for a second time, and given out once.
    pub async fn take(&self, room: &RoomId, limit: u64) -> Option<Page> {
        let (serial, mut fetch) = {
            let mut slot = self.slot();
            let latest = slot.latest.as_mut().filter(|p| p.room == room && p.limit == limit)?;
            (latest.serial, latest.fetch.take()?)
        };
        let page = (&mut fetch.0).await.ok().flatten();
        let latest = self.slot().latest.take_if(|p| p.serial == serial)?;
        let page = page?;
        let ids = page.chunk.iter().filter_map(|event| event.get_field("event_id").ok().flatten());
        latest.seen.covered(latest.asked.elapsed(), &ids.collect()).then_some(page)
    }

    /// Takes note of what sync brought. To be called before any of it is told to anyone.
    pub fn note(&self, rooms: &RoomUpdates) {
        let mut slot = self.slot();
        // Too old to serve, so there is nothing to keep count for.
        slot.latest.take_if(|p| p.asked.elapsed() >= KEPT);
        let Some(latest) = slot.latest.as_mut() else { return };
        if let Some(update) = rooms.joined.get(&latest.room) {
            let events =
                update.timeline.events.iter().map(|event| event.event_id().map(ToOwned::to_owned));
            latest.seen.note(update.timeline.limited, events);
        }
        latest.seen.gap |= rooms.left.contains_key(&latest.room);
    }

    /// Sync lost track, so what the page lacks cannot be known.
    pub fn distrust(&self) {
        if let Some(latest) = self.slot().latest.as_mut() {
            latest.seen.gap = true;
        }
    }

    /// Ends the prefetch, and lets no other one start: the stores are about to be closed.
    pub fn close(&self) {
        let mut slot = self.slot();
        slot.closed = true;
        slot.latest = None;
    }

    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(names: &[&str]) -> HashSet<OwnedEventId> {
        names.iter().map(|name| OwnedEventId::try_from(*name).unwrap()).collect()
    }

    #[test]
    fn a_page_serves_only_while_it_holds_all_that_arrived() {
        let page = ids(&["$1", "$2"]);
        let young = Duration::from_secs(1);
        let mut seen = Seen::default();
        assert!(seen.covered(young, &page));
        assert!(!seen.covered(KEPT, &page));
        seen.note(false, ids(&["$2"]).into_iter().map(Some));
        assert!(seen.covered(young, &page));
        seen.note(false, ids(&["$3"]).into_iter().map(Some));
        assert!(!seen.covered(young, &page));
    }

    #[test]
    fn a_page_is_dropped_when_sync_skipped_something() {
        let page = ids(&["$1"]);
        for (limited, event) in [(true, ids(&["$1"]).into_iter().next()), (false, None)] {
            let mut seen = Seen::default();
            seen.note(limited, std::iter::once(event));
            assert!(!seen.covered(Duration::ZERO, &page));
        }
    }
}
