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

/// Refuses a single event that a strict caller asked for.
pub fn allow(policy: &Value, event: Value) -> Result<Value, OpError> {
    if strict(policy) && is_doubtful(&event) {
        return Err(OpError::new("denied", "the sender of this message is not verified")
            .hint("this server leaves such messages out (--verified-only)"));
    }
    Ok(event)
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
        if event.get(EDIT_MARK).is_some() {
            *left_out += 1;
            if let Some(relations) =
                event.pointer_mut("/unsigned/m.relations").and_then(Value::as_object_mut)
            {
                relations.remove("m.replace");
            }
        }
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

/// The mark an event brings along by itself, before anything is known about the people.
fn first_look(event: &TimelineEvent, value: &Value) -> Option<&'static str> {
    match &event.kind {
        TimelineEventKind::Decrypted(event) => doubt(&event.encryption_info.verification_state),
        // It has nothing to read, so there is nothing to doubt.
        TimelineEventKind::UnableToDecrypt { .. } => None,
        TimelineEventKind::PlainText { .. } => {
            // The state of a room is never encrypted, and neither are deletions.
            let open = value.get("state_key").is_some()
                || matches!(value["type"].as_str(), Some("m.room.redaction" | "m.room.encrypted"))
                || value.pointer("/unsigned/redacted_because").is_some();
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
    }

    #[test]
    fn a_sender_cannot_bring_marks_along() {
        let event = json!({ "type": "x", MARK: "a", EDIT_MARK: "b", WITHHELD: "c" });
        assert_eq!(unmarked(event), json!({ "type": "x" }));
    }
}
