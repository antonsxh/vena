//! Turns raw Matrix events into the flat messages agents read. Pure functions over JSON.

use serde_json::{Map, Value, json};

use crate::trust::{self, EDIT_MARK, MARK, OPEN_ROOM, UNREADABLE, WITHHELD};

/// The poll field of an event, under its stable or its older name.
fn poll<'a>(content: &'a Value, part: &str) -> Option<&'a Value> {
    content
        .get(format!("m.poll.{part}"))
        .or_else(|| content.get(format!("org.matrix.msc3381.poll.{part}")))
}

fn poll_text(v: &Value) -> Option<&str> {
    let stable = v.pointer("/m.text/0/body").and_then(Value::as_str);
    stable.or_else(|| v["org.matrix.msc1767.text"].as_str()).or_else(|| v["body"].as_str())
}

/// The question and answers of a poll's first event, or nothing when it is not one.
fn poll_start(content: &Value) -> Option<(String, Value)> {
    let start = poll(content, "start")?;
    // Newer polls put the text into the question, one level down.
    let question = &start["question"];
    let question = poll_text(question).or_else(|| poll_text(&question["m.text"]))?;
    let answers: Vec<Value> = start["answers"]
        .as_array()?
        .iter()
        .take(20)
        .filter_map(|a| {
            let id = a["id"].as_str().or_else(|| a["m.id"].as_str())?;
            Some(json!({ "id": id, "text": poll_text(a)? }))
        })
        .collect();
    let max = start["max_selections"].as_u64().unwrap_or(1).max(1);
    let open = start["kind"].as_str().is_some_and(|kind| !kind.ends_with("undisclosed"));
    Some((question.to_owned(), json!({ "answers": answers, "max": max, "disclosed": open })))
}

/// Counts a poll from its first event and everything that refers to it: the last vote of each
/// person counts, cast before the end, with no more choices than allowed.
pub fn tally(start: &Value, related: &[Value], me: &str) -> Option<Value> {
    // What could not be decrypted is neither a question nor a vote, whatever stands beside it.
    if trust::is_sealed(start) {
        return None;
    }
    let related: Vec<&Value> = related.iter().filter(|e| !trust::is_sealed(e)).collect();
    let (question, mut out) = poll_start(start.get("content")?)?;
    let ts = |e: &&Value| e["origin_server_ts"].as_u64().unwrap_or(0);
    // Only whoever asked can end it here; moderators may too, but their power is not known.
    let end = related
        .iter()
        .filter(|e| poll(&e["content"], "end").is_some() && e["sender"] == start["sender"])
        .map(ts)
        .min();
    let mut votes: std::collections::BTreeMap<&str, (u64, Vec<&str>)> = Default::default();
    let max = out["max"].as_u64().unwrap_or(1) as usize;
    let known: Vec<String> = out["answers"]
        .as_array()?
        .iter()
        .filter_map(|a| a["id"].as_str().map(ToOwned::to_owned))
        .collect();
    for event in &related {
        let Some(vote) = poll(&event["content"], "response") else { continue };
        let Some(sender) = event["sender"].as_str() else { continue };
        if end.is_some_and(|end| ts(event) > end) {
            continue;
        }
        let answers = vote["answers"].as_array().or_else(|| vote.as_array());
        let mut chosen: Vec<&str> = Vec::new();
        for id in answers.into_iter().flatten().filter_map(Value::as_str) {
            if known.iter().any(|k| k == id) && !chosen.contains(&id) && chosen.len() < max {
                chosen.push(id);
            }
        }
        let last = votes.entry(sender).or_default();
        if ts(event) >= last.0 {
            *last = (ts(event), chosen);
        }
    }
    let count = |id: &str| votes.values().filter(|(_, chosen)| chosen.contains(&id)).count();
    let mine = votes.get(me).map(|(_, chosen)| chosen.clone()).unwrap_or_default();
    let hidden = out["disclosed"] == json!(false) && end.is_none();
    for answer in out["answers"].as_array_mut()? {
        let id = answer["id"].as_str().unwrap_or_default().to_owned();
        // A secret poll shows its counts once it is over.
        if !hidden {
            answer["votes"] = json!(count(&id));
        }
        if mine.contains(&id.as_str()) {
            answer["mine"] = json!(true);
        }
    }
    out["question"] = json!(question);
    out["voters"] = json!(votes.values().filter(|(_, chosen)| !chosen.is_empty()).count());
    out["ended"] = json!(end.is_some());
    // Votes are only as good as the devices they came from.
    let doubtful = related.iter().filter(|e| mark(e, MARK).is_some()).count();
    if doubtful > 0 {
        out["unverified_votes"] = json!(doubtful);
    }
    Some(out)
}

/// What one timeline event means to a reader.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Message(Value),
    Edit {
        target: String,
        sender: String,
        body: String,
        event_id: String,
        /// Why its sender is in doubt.
        doubt: Option<Value>,
    },
    Reaction {
        target: String,
        sender: String,
        key: String,
        event_id: String,
    },
    Redaction {
        target: String,
        sender: String,
    },
    /// A vote in a poll, or its end.
    Poll {
        target: String,
        sender: String,
    },
}

/// What a reaction shows. A custom emoji is an address, which says nothing to a reader; its
/// shortcode always keeps its colons, so that it cannot pass for a common emoji.
fn reaction_key(content: &Value) -> Option<String> {
    let key = text(content, "/m.relates_to/key")?;
    if !key.starts_with("mxc://") {
        return Some(key.into());
    }
    let named =
        text(content, "/shortcode").or_else(|| text(content, "/com.beeper.reaction.shortcode"));
    let name: String = named.unwrap_or_default().trim_matches(':').chars().take(100).collect();
    Some(format!(":{}:", if name.is_empty() { "custom emoji" } else { &name }))
}

/// The value of an attribute in an HTML tag, with the few entities that occur in names.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag;
    while let Some(at) = rest.find(name) {
        let (before, after) = (&rest[..at], &rest[at + name.len()..]);
        rest = after;
        let quoted = after.trim_start().strip_prefix('=').map(str::trim_start);
        if !before.ends_with(char::is_whitespace) {
            continue;
        }
        let Some(quoted) = quoted else { continue };
        let Some(quote) = quoted.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            continue;
        };
        let value = quoted[1..].split(quote).next()?;
        let value = value.replace("&quot;", "\"").replace("&#39;", "'");
        return Some(value.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"));
    }
    None
}

/// The custom emoji of a message, by shortcode and address. Pictures in the text that are none, or
/// that lead somewhere else than to a homeserver, are left out.
fn custom_emoji(content: &Value) -> Vec<(String, String)> {
    let html = text(content, "/formatted_body").unwrap_or_default();
    let mut out: Vec<(String, String)> = Vec::new();
    for part in html.split("<img").skip(1).take(200) {
        let tag = part.split('>').next().unwrap_or_default();
        let marked = tag.contains("data-mx-emoticon") || tag.contains("data-mx-emote");
        let url = attribute(tag, "src").filter(|url| marked && url.starts_with("mxc://"));
        let Some(url) = url else { continue };
        let name = attribute(tag, "title").or_else(|| attribute(tag, "alt")).unwrap_or_default();
        let name: String = name.trim_matches(':').chars().take(100).collect();
        if !name.is_empty() && !out.iter().any(|(_, known)| *known == url) && out.len() < 50 {
            out.push((name, url));
        }
    }
    out
}

/// Why the sender of an event is in doubt, where that is worth telling.
fn mark(event: &Value, key: &str) -> Option<Value> {
    let code = text(event, &format!("/{key}"))?;
    (![OPEN_ROOM, UNREADABLE].contains(&code)).then(|| trust::describe(code))
}

fn text<'a>(v: &'a Value, path: &str) -> Option<&'a str> {
    v.pointer(path).and_then(Value::as_str)
}

/// The body without the quoted fallback older clients put in front of replies.
fn strip_reply_fallback(body: &str) -> &str {
    if !body.starts_with("> ") {
        return body;
    }
    let mut rest = body;
    while rest.starts_with("> ") || rest.starts_with(">\n") {
        match rest.find('\n') {
            Some(end) => rest = &rest[end + 1..],
            None => return body,
        }
    }
    rest.strip_prefix('\n').unwrap_or(rest)
}

fn mentions(content: &Value, body: &str, me: &str) -> bool {
    if content.pointer("/m.mentions/room") == Some(&Value::Bool(true)) {
        return true;
    }
    let listed = content
        .pointer("/m.mentions/user_ids")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.iter().any(|id| id == me));
    listed || (!me.is_empty() && body.contains(me))
}

/// The type of a message that could not be decrypted.
const SEALED: &str = "undecryptable";

pub fn classify(event: &Value, me: &str) -> Option<Item> {
    // A state event is not a message, whatever its type says.
    if event.get("state_key").is_some() {
        return None;
    }
    let kind = text(event, "/type")?;
    let sender = text(event, "/sender")?;
    let event_id = text(event, "/event_id")?;
    let content = event.get("content")?;
    if kind == "m.room.redaction" {
        let target = text(event, "/redacts").or_else(|| text(content, "/redacts"))?;
        return Some(Item::Redaction { target: target.into(), sender: sender.into() });
    }
    // A redacted event keeps its place but has nothing left to read.
    if event.pointer("/unsigned/redacted_because").is_some() {
        return None;
    }
    let relation = text(content, "/m.relates_to/rel_type");
    let ts = event["origin_server_ts"].as_u64().unwrap_or(0);
    if trust::is_sealed(event) {
        // An edit that cannot be read is no message of its own.
        if relation == Some("m.replace") {
            return None;
        }
        // Whatever else stands beside the ciphertext, the server could have written.
        let mut out = json!({
            "event_id": event_id, "sender": sender, "ts": ts, "type": SEALED, "body": "",
        });
        if let Some(reason) = event.get(WITHHELD) {
            out["withheld"] = reason.clone();
        }
        if sender == me {
            out["own"] = json!(true);
        }
        return Some(Item::Message(out));
    }
    let target = text(content, "/m.relates_to/event_id");
    if kind == "m.reaction" {
        return Some(Item::Reaction {
            target: target?.into(),
            sender: sender.into(),
            key: reaction_key(content)?,
            event_id: event_id.into(),
        });
    }
    if relation == Some("m.replace") {
        let body = text(content, "/m.new_content/body").or_else(|| text(content, "/body"))?;
        return Some(Item::Edit {
            target: target?.into(),
            sender: sender.into(),
            body: body.into(),
            event_id: event_id.into(),
            doubt: mark(event, MARK),
        });
    }

    if poll(content, "response").is_some() || poll(content, "end").is_some() {
        return Some(Item::Poll { target: target?.into(), sender: sender.into() });
    }
    let asked = if kind.contains("poll.start") { poll_start(content) } else { None };

    let mut out = Map::new();
    out.insert("event_id".into(), json!(event_id));
    out.insert("sender".into(), json!(sender));
    out.insert("ts".into(), json!(ts));
    let (label, body) = match kind {
        "m.room.message" => {
            let msgtype = text(content, "/msgtype")?;
            (msgtype.strip_prefix("m.").unwrap_or(msgtype).to_owned(), text(content, "/body")?)
        }
        _ if asked.is_some() => {
            ("poll".to_owned(), asked.as_ref().map(|(q, _)| q.as_str()).unwrap_or(""))
        }
        "m.sticker" => ("sticker".to_owned(), text(content, "/body").unwrap_or("")),
        _ => return None,
    };
    let reply_to = text(content, "/m.relates_to/m.in_reply_to/event_id");
    let body = if reply_to.is_some() { strip_reply_fallback(body) } else { body };
    out.insert("type".into(), json!(label));
    let emoji = custom_emoji(content);
    // Some clients put the address of the picture where the text for others belongs.
    let shown = emoji
        .iter()
        .fold(body.to_owned(), |body, (name, url)| body.replace(url, &format!(":{name}:")));
    out.insert("body".into(), json!(shown));
    if !emoji.is_empty() {
        let list: Vec<Value> =
            emoji.iter().map(|(name, url)| json!({ "shortcode": name, "url": url })).collect();
        out.insert("emoji".into(), json!(list));
    }
    if let Some(doubt) = mark(event, MARK) {
        out.insert("unverified".into(), doubt);
    }
    if let Some((_, answers)) = &asked {
        out.insert("poll".into(), answers.clone());
    }
    if sender == me {
        out.insert("own".into(), json!(true));
    } else if mentions(content, body, me) {
        out.insert("mentions_me".into(), json!(true));
    }
    let falling_back = content.pointer("/m.relates_to/is_falling_back") == Some(&Value::Bool(true));
    if let Some(reply_to) = reply_to.filter(|_| !falling_back) {
        out.insert("reply_to".into(), json!(reply_to));
    }
    if relation == Some("m.thread") {
        out.insert("thread".into(), json!(target));
    }
    if content.get("url").is_some() || content.get("file").is_some() {
        let mut media = Map::new();
        // `filename` is only sent when the body is a caption.
        let name = text(content, "/filename").or_else(|| text(content, "/body"));
        media.insert("filename".into(), json!(name));
        for (from, to) in [("mimetype", "mime"), ("size", "size"), ("w", "width"), ("h", "height")]
        {
            if let Some(value) = content.pointer(&format!("/info/{from}")) {
                media.insert(to.into(), value.clone());
            }
        }
        out.insert("media".into(), Value::Object(media));
    }
    let count = event.pointer("/unsigned/m.relations/m.thread/count").and_then(Value::as_u64);
    if let Some(count) = count {
        out.insert("thread_count".into(), json!(count));
    }
    // Servers bundle the newest edit into the event it replaces.
    let bundled = event.pointer("/unsigned/m.relations/m.replace");
    if let Some(edit) =
        bundled.filter(|e| text(e, "/sender") == Some(sender) && !trust::is_sealed(e))
        && let Some(body) = text(edit, "/content/m.new_content/body")
    {
        out.insert("body".into(), json!(body));
        out.insert("edited".into(), json!(true));
        if let Some(doubt) = mark(event, EDIT_MARK) {
            out.entry("unverified").or_insert(doubt);
        }
    }
    Some(Item::Message(Value::Object(out)))
}

/// Folds events, oldest first, into messages: edits by the author replace the body, reactions are
/// counted on their target and redacted messages disappear.
pub fn fold(events: &[Value], me: &str) -> Vec<Value> {
    let items: Vec<Item> = events.iter().filter_map(|e| classify(e, me)).collect();
    let mut messages: Vec<Value> = Vec::new();
    for item in &items {
        if let Item::Message(message) = item {
            // Pages can overlap.
            if !messages.iter().any(|m| m["event_id"] == message["event_id"]) {
                messages.push(message.clone());
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for item in items {
        match item {
            Item::Edit { target, sender, body, doubt, .. } => {
                let found = messages.iter_mut().find(|m| m["event_id"] == target.as_str());
                let editable =
                    |m: &&mut Value| m["sender"] == sender.as_str() && m["type"] != SEALED;
                if let Some(message) = found.filter(editable) {
                    message["body"] = json!(body);
                    message["edited"] = json!(true);
                    // The text shown is the edit's, and so is the doubt.
                    if let Some(doubt) = doubt
                        && message.get("unverified").is_none()
                    {
                        message["unverified"] = doubt;
                    }
                }
            }
            Item::Reaction { target, key, sender, .. } => {
                let found = messages.iter_mut().find(|m| m["event_id"] == target.as_str());
                if let Some(message) = found
                    && message["type"] != SEALED
                    && seen.insert((target.clone(), key.clone(), sender))
                {
                    let count = message["reactions"][&key].as_u64().unwrap_or(0);
                    message["reactions"][&key] = json!(count + 1);
                }
            }
            Item::Redaction { target, .. } => {
                messages.retain(|m| m["event_id"] != target.as_str());
            }
            Item::Message(_) | Item::Poll { .. } => {}
        }
    }
    messages
}

/// A live event as `listen` prints it.
pub fn live(item: Item, room_id: &str, room_name: &str) -> Value {
    let mut out = match item {
        Item::Message(message) => json!({ "type": "message", "message": message }),
        Item::Edit { target, sender, body, event_id, doubt } => {
            let mut edit = json!({
                "type": "edit", "target": target, "sender": sender, "body": body,
                "event_id": event_id,
            });
            if let Some(doubt) = doubt {
                edit["unverified"] = doubt;
            }
            edit
        }
        Item::Reaction { target, sender, key, event_id } => json!({
            "type": "reaction", "target": target, "sender": sender, "key": key, "event_id": event_id
        }),
        Item::Poll { target, sender } => {
            json!({ "type": "vote", "target": target, "sender": sender })
        }
        Item::Redaction { target, sender } => {
            json!({ "type": "redaction", "target": target, "sender": sender })
        }
    };
    out["room_id"] = json!(room_id);
    out["room_name"] = json!(room_name);
    out
}

/// What `wait` is waiting for.
#[derive(Debug, Default, Clone)]
pub struct Want {
    pub room: Option<String>,
    pub sender: Option<String>,
    pub contains: Option<String>,
    pub thread: Option<String>,
    pub mention: bool,
}

impl Want {
    /// Own messages never match: an agent waits for others.
    pub fn matches(&self, room_id: &str, message: &Value) -> bool {
        let has = |key: &str, want: &Option<String>| {
            want.as_ref().is_none_or(|w| message[key].as_str() == Some(w))
        };
        let body = message["body"].as_str().unwrap_or("").to_lowercase();
        message["own"] != json!(true)
            && self.room.as_deref().is_none_or(|r| r == room_id)
            && has("sender", &self.sender)
            && has("thread", &self.thread)
            && (!self.mention || message["mentions_me"] == json!(true))
            && self.contains.as_ref().is_none_or(|c| body.contains(&c.to_lowercase()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "@me:hs";

    fn message(id: &str, sender: &str, body: &str) -> Value {
        json!({"type": "m.room.message", "event_id": id, "sender": sender, "origin_server_ts": 5,
               "content": {"msgtype": "m.text", "body": body}})
    }

    fn related(id: &str, sender: &str, kind: &str, content: Value) -> Value {
        json!({"type": kind, "event_id": id, "sender": sender, "content": content})
    }

    fn edit(id: &str, sender: &str, target: &str, body: &str) -> Value {
        related(
            id,
            sender,
            "m.room.message",
            json!({
            "msgtype": "m.text", "body": format!("* {body}"), "m.new_content": {"body": body},
            "m.relates_to": {"rel_type": "m.replace", "event_id": target}}),
        )
    }

    fn reaction(id: &str, sender: &str, target: &str, key: &str) -> Value {
        related(
            id,
            sender,
            "m.reaction",
            json!({
            "m.relates_to": {"rel_type": "m.annotation", "event_id": target, "key": key}}),
        )
    }

    #[test]
    fn plain_messages_are_flat() {
        let got = fold(&[message("$1", "@a:hs", "hi @me:hs"), message("$2", ME, "yo")], ME);
        assert_eq!(
            got[0],
            json!({"event_id": "$1", "sender": "@a:hs", "ts": 5, "type": "text",
                                  "body": "hi @me:hs", "mentions_me": true})
        );
        assert_eq!(got[1]["own"], json!(true));
    }

    #[test]
    fn only_the_author_can_edit() {
        let events = [message("$1", "@a:hs", "old"), edit("$2", "@b:hs", "$1", "forged")];
        assert_eq!(fold(&events, ME)[0]["body"], "old");
        let events = [message("$1", "@a:hs", "old"), edit("$2", "@a:hs", "$1", "new")];
        let got = fold(&events, ME);
        assert_eq!(
            (got.len(), &got[0]["body"], &got[0]["edited"]),
            (1, &json!("new"), &json!(true))
        );
    }

    #[test]
    fn a_bundled_edit_from_someone_else_is_ignored() {
        let mut event = message("$1", "@a:hs", "old");
        event["unsigned"] = json!({"m.relations": {"m.replace": {
            "sender": "@b:hs", "content": {"m.new_content": {"body": "forged"}}}}});
        assert_eq!(fold(&[event.clone()], ME)[0]["body"], "old");
        event["unsigned"]["m.relations"]["m.replace"]["sender"] = json!("@a:hs");
        assert_eq!(fold(&[event], ME)[0]["body"], "old".replace("old", "forged"));
    }

    #[test]
    fn reactions_count_each_sender_once() {
        let events = [
            message("$1", "@a:hs", "x"),
            reaction("$2", "@b:hs", "$1", "👍"),
            reaction("$3", "@b:hs", "$1", "👍"),
            reaction("$4", "@c:hs", "$1", "👍"),
        ];
        assert_eq!(fold(&events, ME)[0]["reactions"], json!({"👍": 2}));
    }

    #[test]
    fn custom_emoji_read_as_their_shortcode() {
        let mut custom = reaction("$2", "@b:hs", "$1", "mxc://hs/1");
        custom["content"]["shortcode"] = json!(":blob:");
        // Someone calls a picture a thumb up.
        let mut false_friend = reaction("$3", "@b:hs", "$1", "mxc://hs/2");
        false_friend["content"]["com.beeper.reaction.shortcode"] = json!("👍");
        let nameless = reaction("$4", "@b:hs", "$1", "mxc://hs/3");
        let mut said = message("$1", "@a:hs", "hi mxc://hs/1");
        said["content"]["formatted_body"] = json!(
            "hi <img data-mx-emoticon alt=\"a &quot;blob&quot;\" src='mxc://hs/1' title=\":blob:\" />\
             <img src=\"mxc://hs/9\" title=\"no emoji\"><img data-mx-emoticon src=\"https://evil/\" title=\"x\">"
        );
        let got = &fold(&[said, custom, false_friend, nameless], ME)[0];
        assert_eq!(got["body"], "hi :blob:");
        assert_eq!(got["emoji"], json!([{"shortcode": "blob", "url": "mxc://hs/1"}]));
        assert_eq!(got["reactions"], json!({":blob:": 1, ":👍:": 1, ":custom emoji:": 1}));
    }

    #[test]
    fn redacted_messages_disappear() {
        let redaction = json!({"type": "m.room.redaction", "event_id": "$2", "sender": "@a:hs",
                               "redacts": "$1", "content": {}});
        assert!(fold(&[message("$1", "@a:hs", "x"), redaction], ME).is_empty());
        let mut gone = message("$1", "@a:hs", "x");
        gone["unsigned"] = json!({"redacted_because": {}});
        assert!(fold(&[gone], ME).is_empty());
    }

    #[test]
    fn replies_lose_their_fallback_and_threads_their_false_reply() {
        let mut reply = message("$2", "@a:hs", "> <@me:hs> old\n> more\n\nnew");
        reply["content"]["m.relates_to"] = json!({"m.in_reply_to": {"event_id": "$1"}});
        let got = &fold(&[reply], ME)[0];
        assert_eq!((&got["body"], &got["reply_to"]), (&json!("new"), &json!("$1")));
        let mut threaded = message("$3", "@a:hs", "t");
        threaded["content"]["m.relates_to"] = json!({"rel_type": "m.thread", "event_id": "$1",
            "is_falling_back": true, "m.in_reply_to": {"event_id": "$2"}});
        let got = &fold(&[threaded], ME)[0];
        assert_eq!((&got["thread"], got.get("reply_to")), (&json!("$1"), None));
    }

    fn ask(kind: &str, max: u64) -> Value {
        json!({"type": "org.matrix.msc3381.poll.start", "event_id": "$p", "sender": "@a:hs",
            "origin_server_ts": 1, "content": {"org.matrix.msc3381.poll.start": {
            "question": {"org.matrix.msc1767.text": "Lunch?"}, "max_selections": max,
            "kind": format!("org.matrix.msc3381.poll.{kind}"), "answers": [
                {"id": "x", "org.matrix.msc1767.text": "Soup"},
                {"id": "y", "org.matrix.msc1767.text": "Salad"}]}}})
    }

    fn vote(sender: &str, ts: u64, ids: &[&str]) -> Value {
        json!({"type": "org.matrix.msc3381.poll.response", "event_id": format!("$v{ts}"),
            "sender": sender, "origin_server_ts": ts, "content": {
            "m.relates_to": {"rel_type": "m.reference", "event_id": "$p"},
            "org.matrix.msc3381.poll.response": {"answers": ids}}})
    }

    fn end(sender: &str, ts: u64) -> Value {
        json!({"type": "org.matrix.msc3381.poll.end", "event_id": "$e", "sender": sender,
            "origin_server_ts": ts, "content": {"org.matrix.msc3381.poll.end": {},
            "m.relates_to": {"rel_type": "m.reference", "event_id": "$p"}}})
    }

    fn counts(tally: &Value) -> Vec<Option<u64>> {
        tally["answers"].as_array().unwrap().iter().map(|a| a["votes"].as_u64()).collect()
    }

    #[test]
    fn a_poll_reads_as_a_message() {
        let got = &fold(&[ask("disclosed", 1), vote(ME, 2, &["x"])], ME)[..];
        assert_eq!(got.len(), 1);
        assert_eq!((&got[0]["type"], &got[0]["body"]), (&json!("poll"), &json!("Lunch?")));
        assert_eq!(got[0]["poll"]["answers"][1], json!({"id": "y", "text": "Salad"}));
    }

    #[test]
    fn the_last_vote_of_each_person_counts() {
        let events = [
            vote("@b:hs", 5, &["y"]),
            vote("@b:hs", 3, &["x"]),
            vote(ME, 4, &["x", "y"]),
            vote("@c:hs", 6, &["nonsense"]),
            vote("@d:hs", 2, &["x"]),
            vote("@d:hs", 7, &[]),
        ];
        let got = tally(&ask("disclosed", 1), &events, ME).unwrap();
        assert_eq!(counts(&got), [Some(1), Some(1)]);
        assert_eq!((&got["voters"], &got["answers"][0]["mine"]), (&json!(2), &json!(true)));
    }

    #[test]
    fn only_the_asker_ends_a_poll_and_late_votes_do_not_count() {
        let events = [
            vote("@b:hs", 2, &["x"]),
            end("@b:hs", 3),
            vote("@c:hs", 4, &["x"]),
            end("@a:hs", 5),
            vote("@d:hs", 6, &["x"]),
        ];
        let got = tally(&ask("disclosed", 1), &events, ME).unwrap();
        assert_eq!((counts(&got), &got["ended"]), (vec![Some(2), Some(0)], &json!(true)));
    }

    #[test]
    fn a_secret_poll_hides_its_counts_until_the_end() {
        let events = [vote("@b:hs", 2, &["x"])];
        assert_eq!(counts(&tally(&ask("undisclosed", 1), &events, ME).unwrap()), [None, None]);
        let events = [vote("@b:hs", 2, &["x"]), end("@a:hs", 3)];
        assert_eq!(
            counts(&tally(&ask("undisclosed", 1), &events, ME).unwrap()),
            [Some(1), Some(0)]
        );
    }

    #[test]
    fn a_thread_root_counts_its_answers() {
        let mut root = message("$1", "@a:hs", "root");
        root["unsigned"] = json!({"m.relations": {"m.thread": {"count": 3}}});
        assert_eq!(fold(&[root.clone()], ME)[0]["thread_count"], 3);
        for forged in [json!("click here"), json!(-1), json!(1.5), json!({ "a": 1 }), json!(null)] {
            root["unsigned"]["m.relations"]["m.thread"]["count"] = forged;
            assert_eq!(fold(&[root.clone()], ME)[0].get("thread_count"), None);
        }
    }

    #[test]
    fn nothing_beside_a_ciphertext_gets_into_the_message() {
        let mut sealed = related(
            "$1",
            "@a:hs",
            "m.room.encrypted",
            json!({
                "ciphertext": "x", "msgtype": "m.image", "body": "forged", "filename": "forged",
                "url": "mxc://hs/1", "info": { "mimetype": "forged" },
                "formatted_body": "<img data-mx-emoticon src=\"mxc://hs/1\" title=\"forged\">",
                "m.mentions": { "user_ids": [ME] },
                "m.relates_to": { "rel_type": "m.thread", "event_id": "$forged",
                    "m.in_reply_to": { "event_id": "$forged" } },
                "org.matrix.msc3381.poll.start": { "question": { "body": "forged" }, "answers": [] },
            }),
        );
        sealed[MARK] = json!(UNREADABLE);
        sealed[WITHHELD] = json!("device_not_verified");
        sealed["origin_server_ts"] = json!("forged");
        sealed["unsigned"] = json!({ "m.relations": {
            "m.thread": { "count": 3 },
            "m.replace": { "sender": "@a:hs", "content": { "m.new_content": { "body": "forged" } } },
        } });
        let placeholder = json!({ "event_id": "$1", "sender": "@a:hs", "ts": 0, "body": "",
            "type": "undecryptable", "withheld": "device_not_verified" });
        // Separate edits and reactions cannot add text to the placeholder either.
        let events = [
            sealed.clone(),
            edit("$2", "@a:hs", "$1", "forged"),
            reaction("$3", "@b:hs", "$1", "forged"),
        ];
        assert_eq!(fold(&events, ME), std::slice::from_ref(&placeholder));
        let item = classify(&sealed, ME).unwrap();
        assert_eq!(live(item, "!r", "r")["message"], placeholder);

        // Neither is it an edit, a vote or a poll.
        let mut change = edit("$3", "@a:hs", "$4", "forged");
        change["type"] = json!("m.room.encrypted");
        assert_eq!(classify(&change, ME), None);
        let mut odd = vote("@b:hs", 2, &["x"]);
        odd["type"] = json!("m.room.encrypted");
        let poll = ask("disclosed", 1);
        assert_eq!(tally(&poll, &[odd], ME).unwrap()["voters"], 0);
        let mut poll = poll;
        poll["type"] = json!("m.room.encrypted");
        assert_eq!(tally(&poll, &[], ME), None);

        // An edit the server bundled, still sealed, changes nothing.
        let mut message = message("$1", "@a:hs", "old");
        message["unsigned"] = json!({ "m.relations": { "m.replace": { "type": "m.room.encrypted",
            "sender": "@a:hs", "content": { "m.new_content": { "body": "forged" } } } } });
        assert_eq!(fold(&[message], ME)[0]["body"], "old");
    }

    #[test]
    fn media_is_described_and_undecryptable_events_are_shown() {
        let image = related(
            "$1",
            "@a:hs",
            "m.room.message",
            json!({
            "msgtype": "m.image", "body": "look", "filename": "a.png", "url": "mxc://hs/1",
            "info": {"mimetype": "image/png", "size": 3}}),
        );
        let got = fold(&[image, related("$2", "@a:hs", "m.room.encrypted", json!({}))], ME);
        assert_eq!(got[0]["media"], json!({"filename": "a.png", "mime": "image/png", "size": 3}));
        assert_eq!(got[1]["type"], "undecryptable");
    }

    #[test]
    fn doubts_about_the_sender_follow_the_text_that_is_shown() {
        let mut doubtful = message("$1", "@a:hs", "pay me");
        doubtful[MARK] = json!("unsigned_device");
        let got = &fold(&[doubtful], ME)[0];
        assert_eq!(got["unverified"]["code"], "unsigned_device");
        assert!(got["unverified"]["warning"].as_str().unwrap().contains("not verified"));

        // An honest message with a doubtful edit is doubtful.
        let mut forged = edit("$2", "@a:hs", "$1", "new");
        forged[MARK] = json!("not_encrypted");
        let got = &fold(&[message("$1", "@a:hs", "old"), forged], ME)[0];
        assert_eq!(
            (&got["body"], &got["unverified"]["code"]),
            (&json!("new"), &json!("not_encrypted"))
        );

        let mut bundled = message("$1", "@a:hs", "old");
        bundled["unsigned"] = json!({"m.relations": {"m.replace": {
            "sender": "@a:hs", "content": {"m.new_content": {"body": "new"}}}}});
        bundled[EDIT_MARK] = json!("not_encrypted");
        assert_eq!(fold(&[bundled], ME)[0]["unverified"]["code"], "not_encrypted");

        // Where nothing is encrypted, a warning on every message would say nothing.
        let mut open = message("$1", "@a:hs", "hi");
        open[MARK] = json!(OPEN_ROOM);
        assert_eq!(fold(&[open], ME)[0].get("unverified"), None);
    }

    #[test]
    fn doubtful_votes_are_counted_apart() {
        let mut odd = vote("@b:hs", 2, &["x"]);
        odd[MARK] = json!("not_encrypted");
        let got = tally(&ask("disclosed", 1), &[odd, vote(ME, 3, &["x"])], ME).unwrap();
        assert_eq!(got["unverified_votes"], 1);
    }

    #[test]
    fn wait_never_matches_own_messages() {
        let events = [message("$1", "@a:hs", "Deploy DONE"), message("$2", ME, "deploy done")];
        let got = fold(&events, ME);
        let want =
            Want { room: Some("!r".into()), contains: Some("done".into()), ..Want::default() };
        assert!(want.matches("!r", &got[0]));
        assert!(!want.matches("!other", &got[0]));
        assert!(!want.matches("!r", &got[1]));
        let mention = Want { mention: true, ..Want::default() };
        assert!(!mention.matches("!r", &got[0]));
    }
}
