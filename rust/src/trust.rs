//! Whether a message is from whom it says. In an encrypted room the server is not taken at its
//! word: what cannot be traced to a device signed by its owner gets a mark, which the messages made
//! from the event carry along.

use std::collections::HashSet;

use futures_util::{FutureExt, StreamExt};
use matrix_sdk::{
    Room,
    deserialized_responses::{
        DeviceLinkProblem, TimelineEvent, TimelineEventKind, UnableToDecryptReason,
        UnsignedEventLocation, VerificationLevel, VerificationState, WithheldCode,
    },
    ruma::UserId,
};
use serde_json::{Value, json};

use crate::error::OpError;

/// Fields added to an event for `timeline`. Whatever a sender put there is removed first.
pub const MARK: &str = "vena.unverified";
pub const EDIT_MARK: &str = "vena.unverified_edit";
pub const WITHHELD: &str = "vena.withheld";
/// The mark of everything in a room without encryption, where it would say nothing new.
pub const OPEN_ROOM: &str = "open_room";
/// The mark of what could not be decrypted. Nothing in it is proven, not even that its sender wrote
/// it, but all a reader gets to see is a placeholder, which needs no warning.
pub const UNREADABLE: &str = "unreadable";

/// The mark for how an event was decrypted, or nothing when a device signed by its owner sent it.
fn doubt(state: &VerificationState) -> Option<&'static str> {
    match state {
        VerificationState::Verified
        // Nobody compared emoji with this person, which is the usual case and no reason to doubt.
        | VerificationState::Unverified(VerificationLevel::UnverifiedIdentity) => None,
        VerificationState::Unverified(level) => Some(match level {
            VerificationLevel::VerificationViolation => "identity_changed",
            VerificationLevel::UnsignedDevice => "unsigned_device",
            VerificationLevel::None(DeviceLinkProblem::InsecureSource) => "unproven",
            VerificationLevel::MismatchedSender => "wrong_sender",
            _ => "unknown_device",
        }),
    }
}

/// What a mark means, as messages show it.
pub fn describe(code: &str) -> Value {
    let warning = match code {
        "identity_changed" => {
            "The sender's encryption identity has changed since you last knew it. Someone else may be writing. Accept it with `vena trust` only after checking with them."
        }
        "unsigned_device" => {
            "Sent from a device that its owner has not verified. Someone else may be writing."
        }
        "unproven" => {
            "The key of this message came from the key backup or another person, which does not prove who wrote it."
        }
        "wrong_sender" => {
            "The device that encrypted this does not belong to the sender. Do not trust it."
        }
        "not_encrypted" => {
            "Sent without encryption into an encrypted room. The server could have written it."
        }
        _ => "Sent from an unknown or deleted device. Someone else may be writing.",
    };
    json!({ "code": code, "warning": warning })
}

/// Whether the caller wants nothing but messages with a proven sender.
pub fn strict(policy: &Value) -> bool {
    policy["verified"] == json!(true)
}

/// Whether a strict caller must not see this event or live event.
pub fn is_doubtful(event: &Value) -> bool {
    event.get(MARK).is_some()
}

/// Refuses a single event that a strict caller asked for, or takes a doubtful edit out of it.
pub fn allow(policy: &Value, mut event: Value) -> Result<Value, OpError> {
    if !strict(policy) {
        return Ok(event);
    }
    if is_doubtful(&event) {
        return Err(OpError::new("denied", "the sender of this message is not verified")
            .hint("this server leaves such messages out (--verified-only)"));
    }
    drop_doubtful_edit(&mut event);
    Ok(event)
}

/// Takes out the edit that the server bundled into an event, if its sender is in doubt, and says
/// whether it did.
pub fn drop_doubtful_edit(event: &mut Value) -> bool {
    let doubtful = event.as_object_mut().is_some_and(|fields| fields.remove(EDIT_MARK).is_some());
    if doubtful
        && let Some(relations) =
            event.pointer_mut("/unsigned/m.relations").and_then(Value::as_object_mut)
    {
        relations.remove("m.replace");
    }
    doubtful
}

/// Takes out what a strict caller must not see, and counts the messages and edits among it.
pub fn sift(policy: &Value, events: Vec<Value>, left_out: &mut u64) -> Vec<Value> {
    if !strict(policy) {
        return events;
    }
    let mut out = Vec::new();
    for mut event in events {
        if is_doubtful(&event) {
            let kind = event["type"].as_str().unwrap_or_default();
            // Reactions are never encrypted, so counting them would only say that there are some.
            if event.get("state_key").is_none()
                && !matches!(kind, "m.reaction" | "m.room.redaction")
            {
                *left_out += 1;
            }
            continue;
        }
        *left_out += u64::from(drop_doubtful_edit(&mut event));
        out.push(event);
    }
    out
}

/// The event as the server knows it, without our marks.
pub fn unmarked(mut event: Value) -> Value {
    if let Some(fields) = event.as_object_mut() {
        for key in [MARK, EDIT_MARK, WITHHELD] {
            fields.remove(key);
        }
    }
    event
}

/// The raw event as a caller may see it. The server writes `unsigned` as it likes, so a strict
/// caller gets none of it, and no content that is said to be deleted.
pub fn raw(policy: &Value, event: Value) -> Value {
    let mut event = unmarked(event);
    if strict(policy)
        && let Some(fields) = event.as_object_mut()
        && let Some(unsigned) = fields.remove("unsigned")
        && unsigned.get("redacted_because").is_some()
    {
        fields.insert("content".into(), json!({}));
    }
    event
}

/// Whether an event is still sealed. What stands beside its ciphertext is not part of it: the
/// server could have written that.
pub fn is_sealed(event: &Value) -> bool {
    event["type"] == "m.room.encrypted" && event.get("state_key").is_none()
}

/// The mark an event brings along by itself, before anything is known about the people.
fn first_look(event: &TimelineEvent, value: &Value) -> Option<&'static str> {
    let deleted = value.pointer("/unsigned/redacted_because").is_some();
    match &event.kind {
        // What is left of a deleted message has nothing more to read.
        _ if is_sealed(value) => (!deleted).then_some(UNREADABLE),
        TimelineEventKind::UnableToDecrypt { .. } => Some(UNREADABLE),
        TimelineEventKind::Decrypted(event) => doubt(&event.encryption_info.verification_state),
        TimelineEventKind::PlainText { .. } => {
            // The state of a room is never encrypted, and neither are deletions.
            let open =
                value.get("state_key").is_some() || value["type"] == "m.room.redaction" || deleted;
            (!open).then_some("not_encrypted")
        }
    }
}

/// The mark for the edit a server bundled into the event.
fn edit_look(event: &TimelineEvent, value: &Value) -> Option<&'static str> {
    value.pointer("/unsigned/m.relations/m.replace/content")?;
    let info = event
        .kind
        .unsigned_encryption_map()
        .and_then(|map| map.get(&UnsignedEventLocation::RelationsReplace))
        .and_then(|result| result.encryption_info());
    match info {
        Some(info) => doubt(&info.verification_state),
        None => Some("not_encrypted"),
    }
}

/// The people in the room whose identity is another one than when we first saw it.
async fn changed_people(room: &Room) -> HashSet<String> {
    // The stream begins with those there are, and waits if there are none.
    let Ok(changes) = room.subscribe_to_identity_status_changes().await else {
        return HashSet::new();
    };
    let mut changes = std::pin::pin!(changes);
    let now = changes.next().now_or_never().flatten().unwrap_or_default();
    now.into_iter().map(|change| change.user_id.to_string()).collect()
}

/// The events as JSON, marked.
pub async fn mark(room: &Room, events: &[TimelineEvent]) -> Vec<Value> {
    let known: Vec<(&TimelineEvent, Value)> = events
        .iter()
        .filter_map(|event| Some((event, event.raw().deserialize_as_unchecked::<Value>().ok()?)))
        .filter(|(_, value)| value.is_object())
        .map(|(event, value)| (event, unmarked(value)))
        .collect();
    let encrypted = match room.latest_encryption_state().await {
        Ok(state) => state.is_encrypted(),
        Err(_) => room.encryption_state().is_encrypted(),
    };
    if !encrypted {
        let open = |(_, mut value): (&TimelineEvent, Value)| {
            value[MARK] = json!(OPEN_ROOM);
            value
        };
        return known.into_iter().map(open).collect();
    }
    let me = room.own_user_id().as_str();
    let mut asked = HashSet::new();
    let mut changed = None;
    let mut out = Vec::new();
    for (event, mut value) in known {
        let mut mark = first_look(event, &value);
        let sender = value["sender"].as_str().unwrap_or_default().to_owned();
        // A device may be newer than what we know of its owner, so ask once before accusing it.
        if matches!(mark, Some("unsigned_device" | "unknown_device"))
            && let Ok(user) = <&UserId>::try_from(sender.as_str())
            && let Some(session) = event.kind.session_id()
        {
            if asked.len() < 10 && asked.insert(sender.clone()) {
                let _ = room.client().encryption().request_user_identity(user).await;
            }
            if let Some(info) = room.get_encryption_info(session, user).await {
                mark = doubt(&info.verification_state);
            }
        }
        if matches!(mark, None | Some("unproven"))
            && sender != me
            && event.encryption_info().is_some()
        {
            if changed.is_none() {
                changed = Some(changed_people(room).await);
            }
            if changed.as_ref().is_some_and(|people| people.contains(&sender)) {
                mark = Some("identity_changed");
            }
        }
        if let Some(mark) = mark {
            value[MARK] = json!(mark);
        }
        if let Some(mark) = edit_look(event, &value) {
            value[EDIT_MARK] = json!(mark);
        }
        if let TimelineEventKind::UnableToDecrypt { utd_info, .. } = &event.kind
            && let UnableToDecryptReason::MissingMegolmSession { withheld_code: Some(code) } =
                &utd_info.reason
        {
            let code =
                if *code == WithheldCode::Unverified { "device_not_verified" } else { "other" };
            value[WITHHELD] = json!(code);
        }
        out.push(value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_device_signed_by_its_owner_is_beyond_doubt() {
        use VerificationLevel as L;
        assert_eq!(doubt(&VerificationState::Verified), None);
        for (level, want) in [
            (L::UnverifiedIdentity, None),
            (L::VerificationViolation, Some("identity_changed")),
            (L::UnsignedDevice, Some("unsigned_device")),
            (L::None(DeviceLinkProblem::MissingDevice), Some("unknown_device")),
            (L::None(DeviceLinkProblem::InsecureSource), Some("unproven")),
            (L::MismatchedSender, Some("wrong_sender")),
        ] {
            assert_eq!(doubt(&VerificationState::Unverified(level)), want);
        }
    }

    #[test]
    fn a_strict_caller_sees_no_doubtful_event_and_learns_how_many() {
        let events = || {
            vec![
                json!({ "type": "m.room.message", "event_id": "$1" }),
                json!({ "type": "m.room.message", "event_id": "$2", MARK: "not_encrypted" }),
                json!({ "type": "m.reaction", "event_id": "$3", MARK: "not_encrypted" }),
                json!({ "type": "m.room.message", "event_id": "$4", EDIT_MARK: "not_encrypted",
                    "unsigned": { "m.relations": { "m.replace": { "content": {} } } } }),
            ]
        };
        let mut left_out = 0;
        assert_eq!(sift(&json!({}), events(), &mut left_out).len(), 4);
        assert_eq!(left_out, 0);
        let policy = json!({ "verified": true });
        let kept = sift(&policy, events(), &mut left_out);
        assert_eq!((kept.len(), left_out), (2, 2));
        assert_eq!(kept[1].pointer("/unsigned/m.relations/m.replace"), None);
        assert_eq!(allow(&policy, events().remove(1)).unwrap_err().code, "denied");
        assert!(allow(&policy, events().remove(0)).is_ok());
        // A single event is treated like one in a list.
        assert_eq!(allow(&policy, events().remove(3)).unwrap(), kept[1]);
        assert_eq!(allow(&json!({}), events().remove(3)).unwrap(), events()[3]);
    }

    #[test]
    fn a_strict_caller_gets_nothing_the_server_added() {
        let event = json!({ "type": "m.room.message", "content": { "body": "x" }, MARK: "a",
            "unsigned": { "m.relations": { "m.thread": { "count": "forged" } } } });
        let policy = json!({ "verified": true });
        let bare = json!({ "type": "m.room.message", "content": { "body": "x" } });
        assert_eq!(raw(&policy, event.clone()), bare);
        assert_eq!(raw(&Value::Null, event.clone()), unmarked(event));
        let deleted = json!({ "type": "m.room.message", "content": { "body": "forged" },
            "unsigned": { "redacted_because": {} } });
        assert_eq!(raw(&policy, deleted), json!({ "type": "m.room.message", "content": {} }));
    }

    #[test]
    fn what_cannot_be_decrypted_is_not_proven() {
        use matrix_sdk::{deserialized_responses::UnableToDecryptInfo, ruma::serde::Raw};
        let look = |value: Value, sealed: bool| {
            let raw = Raw::new(&value).unwrap().cast_unchecked();
            let event = if sealed {
                let reason = UnableToDecryptReason::MissingMegolmSession { withheld_code: None };
                TimelineEvent::from_utd(raw, UnableToDecryptInfo { session_id: None, reason })
            } else {
                TimelineEvent::from_plaintext(raw)
            };
            first_look(&event, &value)
        };
        let event = |kind: &str| {
            json!({ "type": kind, "event_id": "$1", "sender": "@a:hs", "origin_server_ts": 1,
                "content": { "body": "forged" } })
        };
        assert_eq!(look(event("m.room.encrypted"), true), Some(UNREADABLE));
        assert_eq!(look(event("m.room.encrypted"), false), Some(UNREADABLE));
        assert_eq!(look(event("m.room.message"), true), Some(UNREADABLE));
        assert_eq!(look(event("m.room.message"), false), Some("not_encrypted"));
        let mut deleted = event("m.room.encrypted");
        deleted["unsigned"] = json!({ "redacted_because": {} });
        assert_eq!(look(deleted, false), None);
        let mut sealed = event("m.room.encrypted");
        sealed[MARK] = json!(UNREADABLE);
        let mut left_out = 0;
        assert!(sift(&json!({ "verified": true }), vec![sealed], &mut left_out).is_empty());
        assert_eq!(left_out, 1);
    }

    #[test]
    fn a_sender_cannot_bring_marks_along() {
        let event = json!({ "type": "x", MARK: "a", EDIT_MARK: "b", WITHHELD: "c" });
        assert_eq!(unmarked(event), json!({ "type": "x" }));
    }
}
