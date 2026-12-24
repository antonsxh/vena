//! Image packs: stickers and custom emoji (MSC2545). A pack lives in the state of a room or in the
//! account; the account can enable packs of its rooms everywhere.
//!
//! The names the specification settled on are written, and the older ones, which many clients still
//! use, are read as well and kept up to date where they exist. Packs in the account have only an
//! older name. Pictures in packs are never encrypted.

use std::{
    collections::{BTreeMap, HashSet},
    pin::Pin,
};

use matrix_sdk::{
    Room, RoomState,
    deserialized_responses::RawAnySyncOrStrippedState,
    ruma::{
        OwnedEventId, RoomId,
        api::client::state::get_state_event_for_key,
        events::{
            GlobalAccountDataEventType, StateEventType,
            room::message::{FormattedBody, MessageType, RoomMessageEventContent},
        },
        serde::Raw,
    },
};
use serde_json::{Map, Value, json};

use crate::{
    error::{OpError, OpResult},
    ops::{Args, parents, room_allowed, send_raw},
    session::{Session, room_name},
};

/// Where a pack can be in a room: the settled name, then the older one.
pub const ROOM_PACKS: [&str; 2] = ["m.room.image_pack", "im.ponies.room_emotes"];
const ENABLED: [&str; 2] = ["m.image_pack.rooms", "im.ponies.emote_rooms"];
const USER_PACK: &str = "im.ponies.user_emotes";
const MAX_IMAGES: usize = 1000;
const MAX_FILE: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
struct Image {
    shortcode: String,
    body: Option<String>,
    url: String,
    info: Value,
    sticker: bool,
    emoji: bool,
}

impl Image {
    fn text(&self) -> &str {
        self.body.as_deref().unwrap_or(&self.shortcode)
    }

    fn fits(&self, sticker: bool) -> bool {
        if sticker { self.sticker } else { self.emoji }
    }
}

#[derive(Debug, Clone)]
struct Pack {
    /// `user`, or the room ID and the pack's key with a slash in between.
    id: String,
    source: &'static str,
    name: String,
    attribution: Option<String>,
    images: Vec<Image>,
}

/// What a pack is for, with everything as the answer when it does not say.
fn usage(value: &Value) -> Option<(bool, bool)> {
    let all = value["usage"].as_array().filter(|all| !all.is_empty())?;
    let has = |what: &str| all.iter().any(|u| u == what);
    Some((has("sticker"), has("emoticon")))
}

/// Reads a pack somebody else may have written. Nothing when it is none, or was deleted.
fn parse(id: &str, source: &'static str, fallback: &str, content: &Value) -> Option<Pack> {
    let images = content["images"].as_object()?;
    let about = &content["pack"];
    let general = usage(about).unwrap_or((true, true));
    let images = images
        .iter()
        .filter_map(|(shortcode, image)| {
            let url = image["url"].as_str().filter(|url| url.starts_with("mxc://"))?;
            // Older packs also say it for single images.
            let (sticker, emoji) = usage(image).unwrap_or(general);
            let info = if image["info"].is_object() { image["info"].clone() } else { json!({}) };
            Some(Image {
                shortcode: shortcode.clone(),
                body: image["body"].as_str().filter(|b| !b.is_empty()).map(ToOwned::to_owned),
                url: url.to_owned(),
                info,
                sticker,
                emoji,
            })
        })
        .take(MAX_IMAGES)
        .collect();
    let named = |key: &str| about[key].as_str().filter(|t| !t.is_empty()).map(ToOwned::to_owned);
    Some(Pack {
        id: id.to_owned(),
        source,
        name: named("display_name").unwrap_or_else(|| fallback.to_owned()),
        attribution: named("attribution"),
        images,
    })
}

/// The packs of a room as far as it is synced, by their key.
async fn packs_in(room: &Room, source: &'static str) -> Vec<Pack> {
    let name = room_name(room).await;
    let mut found: BTreeMap<String, Pack> = BTreeMap::new();
    for kind in ROOM_PACKS {
        let events = room.get_state_events(StateEventType::from(kind)).await.unwrap_or_default();
        for event in events {
            let raw = match &event {
                RawAnySyncOrStrippedState::Sync(raw) => raw.deserialize_as_unchecked::<Value>(),
                _ => continue,
            };
            let Ok(event) = raw else { continue };
            let Some(key) = event["state_key"].as_str() else { continue };
            let id = format!("{}/{key}", room.room_id());
            if let Some(pack) = parse(&id, source, &name, &event["content"]) {
                found.entry(key.to_owned()).or_insert(pack);
            }
        }
    }
    found.into_values().collect()
}

async fn account_data(s: &Session, kind: &str) -> Result<Option<Value>, OpError> {
    let data =
        s.client.account().fetch_account_data(GlobalAccountDataEventType::from(kind)).await?;
    Ok(data.and_then(|raw| raw.deserialize_as_unchecked::<Value>().ok()))
}

async fn set_account_data(s: &Session, kind: &str, content: &Value) -> Result<(), OpError> {
    let raw = Raw::new(content).map_err(|e| OpError::new("internal", e.to_string()))?;
    let kind = GlobalAccountDataEventType::from(kind);
    s.client.account().set_account_data_raw(kind, raw.cast_unchecked()).await?;
    Ok(())
}

/// The packs enabled everywhere, as room and key.
fn enabled_in(content: &Value) -> Vec<(String, String)> {
    let rooms = content["rooms"].as_object().into_iter().flatten();
    rooms
        .flat_map(|(room, keys)| {
            let keys = keys.as_object().into_iter().flatten();
            keys.map(|(key, _)| (room.clone(), key.clone()))
        })
        .collect()
}

async fn enabled(s: &Session) -> Result<Vec<(String, String)>, OpError> {
    let mut all: Vec<(String, String)> = Vec::new();
    for kind in ENABLED {
        for entry in account_data(s, kind).await?.iter().flat_map(enabled_in) {
            if !all.contains(&entry) {
                all.push(entry);
            }
        }
    }
    Ok(all)
}

/// Every pack to choose from in a room, in the order the specification asks for, and the enabled
/// ones that cannot be reached.
async fn choices(
    s: &Session,
    room: Option<&Room>,
    policy: &Value,
) -> Result<(Vec<Pack>, Vec<String>), OpError> {
    let mut packs = Vec::new();
    let mut missing = Vec::new();
    if let Some(content) = account_data(s, USER_PACK).await? {
        packs.extend(parse("user", "user", "My pack", &content));
    }
    let mut there: BTreeMap<String, Vec<Pack>> = BTreeMap::new();
    for (room_id, key) in enabled(s).await? {
        if !room_allowed(policy, &room_id) {
            continue;
        }
        if !there.contains_key(&room_id) {
            let known = <&RoomId>::try_from(room_id.as_str()).ok();
            let known = known.and_then(|id| s.client.get_room(id));
            let found = match known.filter(|room| room.state() == RoomState::Joined) {
                Some(room) => packs_in(&room, "enabled").await,
                None => Vec::new(),
            };
            there.insert(room_id.clone(), found);
        }
        let id = format!("{room_id}/{key}");
        match there[&room_id].iter().find(|pack| pack.id == id) {
            Some(pack) => packs.push(pack.clone()),
            None => missing.push(id),
        }
    }
    if let Some(room) = room {
        packs.extend(packs_in(room, "room").await);
        // The spaces around the room, and the spaces around those.
        let parents = parents(s).await;
        let mut seen = HashSet::from([room.room_id().to_string()]);
        let mut around = vec![room.room_id().to_string()];
        for _ in 0..5 {
            let mut next = Vec::new();
            for id in around.iter().flat_map(|id| parents.get(id)).flatten() {
                if seen.insert(id.clone()) {
                    next.push(id.clone());
                }
            }
            for id in next.iter().filter(|id| room_allowed(policy, id)) {
                let space = <&RoomId>::try_from(id.as_str()).ok();
                if let Some(space) = space.and_then(|id| s.client.get_room(id)) {
                    packs.extend(packs_in(&space, "space").await);
                }
            }
            around = next;
        }
    }
    let mut seen = HashSet::new();
    packs.retain(|pack| seen.insert(pack.id.clone()));
    Ok((packs, missing))
}

/// The operations on packs. Boxed, because the compiler runs out of stack on one future that holds
/// those of all operations.
pub fn run<'a>(
    op: &'a str,
    s: &'a Session,
    args: &'a Args<'a>,
) -> Pin<Box<dyn Future<Output = OpResult> + Send + 'a>> {
    match op {
        "packs" => Box::pin(list(s, args)),
        "send_sticker" => Box::pin(send_sticker(s, args)),
        "pack_create" => Box::pin(create(s, args)),
        "pack_add" => Box::pin(add(s, args)),
        "pack_remove" => Box::pin(remove(s, args)),
        "pack_delete" => Box::pin(delete(s, args)),
        _ => Box::pin(enable(s, args)),
    }
}

/// `packs`: what there is to send.
async fn list(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.str("room").map(|name| args.find_room(s, name)).transpose()?;
    let (packs, missing) = choices(s, room.as_ref(), args.policy).await?;
    let limit = args.args["limit"].as_u64().unwrap_or(200).clamp(1, MAX_IMAGES as u64) as usize;
    let filter = args.str("filter").map(str::to_lowercase);
    let wanted = args.str("kind");
    let on: HashSet<String> =
        enabled(s).await?.into_iter().map(|(room, key)| format!("{room}/{key}")).collect();
    let (mut shown, mut total) = (0, 0);
    let mut out = Vec::new();
    for pack in packs {
        let mut images = Vec::new();
        for image in &pack.images {
            let fits = match wanted {
                Some("sticker") => image.sticker,
                Some("emoji") => image.emoji,
                _ => true,
            };
            let named = filter.as_ref().is_none_or(|f| {
                image.shortcode.to_lowercase().contains(f)
                    || image.text().to_lowercase().contains(f)
            });
            if !fits || !named {
                continue;
            }
            total += 1;
            if shown < limit {
                shown += 1;
                images.push(json!({
                    "shortcode": image.shortcode, "body": image.body, "url": image.url,
                    "sticker": image.sticker, "emoji": image.emoji,
                }));
            }
        }
        // A pack without a match is still worth naming, unless only matches were asked for.
        if images.is_empty() && (filter.is_some() || (wanted.is_some() && !pack.images.is_empty()))
        {
            continue;
        }
        out.push(json!({
            "pack": pack.id, "name": pack.name, "source": pack.source,
            "attribution": pack.attribution, "enabled": on.contains(&pack.id), "images": images,
        }));
    }
    Ok(json!({ "packs": out, "total": total, "unavailable": missing }))
}

/// Finds one image by `shortcode`, or `shortcode/pack` where two packs disagree.
async fn choose(
    s: &Session,
    room: &Room,
    policy: &Value,
    wanted: &str,
    sticker: bool,
) -> Result<Image, OpError> {
    let (shortcode, from) = match wanted.split_once('/') {
        Some((shortcode, pack)) => (shortcode, Some(pack)),
        None => (wanted, None),
    };
    let shortcode = shortcode.trim_matches(':');
    let (packs, _) = choices(s, Some(room), policy).await?;
    pick(&packs, shortcode, from, sticker)
}

fn pick(
    packs: &[Pack],
    shortcode: &str,
    from: Option<&str>,
    sticker: bool,
) -> Result<Image, OpError> {
    let mut found: Vec<(&Pack, &Image)> = Vec::new();
    for pack in packs.iter().filter(|p| from.is_none_or(|f| p.id == f || p.name == f)) {
        for image in &pack.images {
            // The same picture in two packs is no reason to ask.
            if image.shortcode == shortcode
                && image.fits(sticker)
                && !found.iter().any(|(_, known)| known.url == image.url)
            {
                found.push((pack, image));
            }
        }
    }
    let what = if sticker { "sticker" } else { "custom emoji" };
    match found.as_slice() {
        [] => Err(OpError::new("not_found", format!("there is no {what} `{shortcode}` here"))
            .hint("`packs` with the room lists what there is")),
        [(_, image)] => Ok((*image).clone()),
        many => {
            Err(OpError::new("ambiguous", format!("several packs have a {what} `{shortcode}`"))
                .hint("name the pack as well: shortcode/pack")
                .details(
                    many.iter().map(|(p, _)| json!({ "pack": p.id, "name": p.name })).collect(),
                ))
        }
    }
}

/// How an event refers to the one it answers and to its thread.
fn relates_to(reply: Option<OwnedEventId>, thread: Option<OwnedEventId>) -> Option<Value> {
    match (reply, thread) {
        (None, None) => None,
        (Some(id), None) => Some(json!({ "m.in_reply_to": { "event_id": id } })),
        (reply, Some(root)) => Some(json!({
            "rel_type": "m.thread", "event_id": root, "is_falling_back": reply.is_none(),
            "m.in_reply_to": { "event_id": reply.unwrap_or(root) },
        })),
    }
}

async fn send_sticker(s: &Session, args: &Args<'_>) -> OpResult {
    let room = args.room(s)?;
    let image = choose(s, &room, args.policy, args.need("sticker")?, true).await?;
    let mut content = json!({ "body": image.text(), "url": image.url, "info": image.info });
    if let Some(relation) = relates_to(args.event("reply_to")?, args.event("thread")?) {
        content["m.relates_to"] = relation;
    }
    let id = send_raw(s, &room, "m.sticker", content, args.txn()?).await?;
    Ok(json!({ "room_id": room.room_id(), "event_id": id, "sticker": image.shortcode }))
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// Replaces `:shortcode:` by its picture, in the text and never inside a tag.
fn with_emoji(html: &str, emoji: &[Image]) -> Result<String, OpError> {
    let mut out = html.to_owned();
    for image in emoji {
        let code = format!(":{}:", image.shortcode);
        let picture = format!(
            r#"<img data-mx-emoticon src="{}" alt="{}" title="{}" height="32" />"#,
            escape(&image.url),
            escape(image.text()),
            escape(&image.shortcode)
        );
        let mut next = String::new();
        let mut hits = 0;
        let mut rest = out.as_str();
        while !rest.is_empty() {
            let (text, tag) = match rest.find('<') {
                Some(at) => rest.split_at(at),
                None => (rest, ""),
            };
            hits += text.matches(&code).count();
            next.push_str(&text.replace(&code, &picture));
            let end = tag.find('>').map_or(tag.len(), |at| at + 1);
            next.push_str(&tag[..end]);
            rest = &tag[end..];
        }
        if hits == 0 {
            return Err(OpError::invalid(format!("the text does not contain `{code}`")));
        }
        out = next;
    }
    Ok(out)
}

/// Puts the custom emoji named in `emoji` into a message.
pub async fn add_emoji(
    s: &Session,
    room: &Room,
    args: &Args<'_>,
    content: &mut RoomMessageEventContent,
) -> Result<(), OpError> {
    let mut emoji = Vec::new();
    for name in args.list("emoji") {
        emoji.push(choose(s, room, args.policy, name, false).await?);
    }
    if emoji.is_empty() {
        return Ok(());
    }
    let (body, formatted) = match &mut content.msgtype {
        MessageType::Text(text) => (&text.body, &mut text.formatted),
        MessageType::Notice(notice) => (&notice.body, &mut notice.formatted),
        _ => return Ok(()),
    };
    let html = match formatted {
        Some(formatted) => formatted.body.clone(),
        None => escape(body).replace('\n', "<br />"),
    };
    *formatted = Some(FormattedBody::html(with_emoji(&html, &emoji)?));
    Ok(())
}

/// A reaction with a custom emoji. Clients without it show the shortcode.
pub async fn reaction(
    s: &Session,
    room: &Room,
    args: &Args<'_>,
    target: &OwnedEventId,
) -> Result<Value, OpError> {
    let image = choose(s, room, args.policy, args.need("key")?, false).await?;
    let shortcode = format!(":{}:", image.shortcode);
    Ok(json!({
        "m.relates_to": { "rel_type": "m.annotation", "event_id": target, "key": image.url },
        "shortcode": shortcode, "com.beeper.reaction.shortcode": shortcode,
    }))
}

/// A pack to be changed.
enum Target {
    User,
    Room { room: Room, key: String },
}

impl Target {
    fn id(&self) -> String {
        match self {
            Self::User => "user".into(),
            Self::Room { room, key } => format!("{}/{key}", room.room_id()),
        }
    }

    /// The pack named by its ID or its display name, within what the policy allows.
    async fn find(s: &Session, args: &Args<'_>) -> Result<Self, OpError> {
        let name = args.need("pack")?;
        if name == "user" {
            // It follows the account into every room.
            args.unrestricted()?;
            return Ok(Self::User);
        }
        if let Some((room, key)) = name.split_once('/')
            && <&RoomId>::try_from(room).is_ok()
        {
            return Ok(Self::Room { room: args.find_room(s, room)?, key: key.to_owned() });
        }
        let mut found = Vec::new();
        for room in s.client.joined_rooms() {
            if room_allowed(args.policy, room.room_id().as_str()) {
                found.extend(packs_in(&room, "room").await.into_iter().filter(|p| p.name == name));
            }
        }
        match found.as_slice() {
            [] => Err(OpError::new("not_found", format!("there is no pack `{name}`"))
                .hint("`packs` lists them with their IDs; `user` is the one of your account")),
            [pack] => {
                let (room, key) = pack.id.split_once('/').unwrap_or_default();
                Ok(Self::Room { room: args.find_room(s, room)?, key: key.to_owned() })
            }
            many => {
                Err(OpError::new("ambiguous", format!("{} packs are called `{name}`", many.len()))
                    .hint("use the ID")
                    .details(many.iter().map(|p| json!({ "pack": p.id })).collect()))
            }
        }
    }

    /// What the server has now, by the names it is kept under. What was synced may be older, and
    /// writing that back would undo somebody's change.
    async fn load(&self, s: &Session) -> Result<Vec<(&'static str, Value)>, OpError> {
        let mut out = Vec::new();
        match self {
            Self::User => {
                if let Some(content) = account_data(s, USER_PACK).await? {
                    out.push((USER_PACK, content));
                }
            }
            Self::Room { room, key } => {
                for kind in ROOM_PACKS {
                    let request = get_state_event_for_key::v3::Request::new(
                        room.room_id().to_owned(),
                        StateEventType::from(kind),
                        key.clone(),
                    );
                    match s.client.send(request).await.map_err(OpError::from) {
                        Ok(answer) => {
                            let content = serde_json::from_str(answer.event_or_content.get());
                            out.push((kind, content.unwrap_or_default()));
                        }
                        Err(error) if error.code == "not_found" => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        out.retain(|(_, content)| content["images"].is_object());
        Ok(out)
    }

    async fn store(&self, s: &Session, kind: &str, content: &Value) -> Result<(), OpError> {
        match self {
            Self::User => set_account_data(s, kind, content).await,
            Self::Room { room, key } => {
                room.send_state_event_raw(kind, key, content.clone()).await?;
                Ok(())
            }
        }
    }

    /// Changes the images of the pack, under every name it has.
    async fn change(
        &self,
        s: &Session,
        change: impl Fn(&mut Map<String, Value>) -> Result<(), OpError>,
    ) -> Result<(), OpError> {
        let mut found = self.load(s).await?;
        if found.is_empty() {
            match self {
                // The account's pack is there as soon as something is put into it.
                Self::User => found.push((USER_PACK, json!({ "images": {}, "pack": {} }))),
                Self::Room { .. } => {
                    return Err(OpError::new(
                        "not_found",
                        format!("there is no pack `{}`", self.id()),
                    )
                    .hint("`pack_create` makes one"));
                }
            }
        }
        for (_, content) in &mut found {
            if let Some(images) = content["images"].as_object_mut() {
                change(images)?;
            }
        }
        for (kind, content) in &found {
            self.store(s, kind, content).await?;
        }
        Ok(())
    }
}

/// The key of a new pack: its name in the plain letters any client can handle.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().take(60) {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() { "pack".into() } else { out.into() }
}

fn is_shortcode(text: &str) -> bool {
    (1..=100).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn create(s: &Session, args: &Args<'_>) -> OpResult {
    let (room, name) = (args.room(s)?, args.need("name")?);
    let target = Target::Room { room, key: slug(name) };
    if !target.load(s).await?.is_empty() {
        return Err(OpError::invalid(format!("there is a pack `{}` already", target.id())));
    }
    let mut about = json!({ "display_name": name });
    match args.str("kind") {
        Some("sticker") => about["usage"] = json!(["sticker"]),
        Some("emoji") => about["usage"] = json!(["emoticon"]),
        _ => {}
    }
    if let Some(attribution) = args.str("attribution") {
        about["attribution"] = json!(attribution);
    }
    target.store(s, ROOM_PACKS[0], &json!({ "images": {}, "pack": about })).await?;
    Ok(json!({ "pack": target.id(), "name": name }))
}

fn is_free(images: &Map<String, Value>, shortcode: &str) -> Result<(), OpError> {
    if images.contains_key(shortcode) {
        return Err(OpError::invalid(format!("the pack has a `{shortcode}` already"))
            .hint("remove it first, or choose another shortcode"));
    }
    Ok(())
}

async fn add(s: &Session, args: &Args<'_>) -> OpResult {
    let target = Target::find(s, args).await?;
    let shortcode = args.need("shortcode")?.trim_matches(':');
    if !is_shortcode(shortcode) {
        return Err(OpError::invalid(
            "a shortcode is up to 100 letters, digits, `-` and `_`, without spaces",
        ));
    }
    let path = args.path(args.need("path")?, true)?;
    let size = std::fs::metadata(&path)?;
    if !size.is_file() || size.len() > MAX_FILE {
        return Err(OpError::invalid(format!(
            "{} is not a file of at most 10 MiB",
            path.display()
        )));
    }
    let data = tokio::fs::read(&path).await?;
    // By what is in it and not by its name, because every client in the room will load it.
    let format = image::guess_format(&data);
    let format = format.map_err(|_| OpError::invalid("this is no PNG, JPEG, GIF or WebP image"))?;
    let picture = crate::picture::decode(&data)?;
    let mime: mime_guess::Mime = format
        .to_mime_type()
        .parse()
        .map_err(|_| OpError::new("internal", "the image has no media type"))?;
    // Known to fail before anything is uploaded, which cannot be taken back.
    for (_, content) in target.load(s).await? {
        if let Some(images) = content["images"].as_object() {
            is_free(images, shortcode)?;
        }
    }
    let url = s.client.media().upload(&mime, data, None).await?.content_uri;
    let mut image = json!({ "url": url, "info": {
        "mimetype": mime.to_string(), "size": size.len(), "w": picture.width(), "h": picture.height(),
    } });
    if let Some(body) = args.str("body") {
        image["body"] = json!(body);
    }
    target
        .change(s, |images| {
            is_free(images, shortcode)?;
            images.insert(shortcode.to_owned(), image.clone());
            Ok(())
        })
        .await?;
    Ok(json!({ "pack": target.id(), "shortcode": shortcode, "url": url }))
}

async fn remove(s: &Session, args: &Args<'_>) -> OpResult {
    let target = Target::find(s, args).await?;
    let shortcode = args.need("shortcode")?.trim_matches(':');
    let found = std::sync::atomic::AtomicBool::new(false);
    target
        .change(s, |images| {
            if images.remove(shortcode).is_some() {
                found.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        })
        .await?;
    if !found.into_inner() {
        return Err(OpError::new("not_found", format!("the pack has no `{shortcode}`")));
    }
    Ok(json!({ "pack": target.id(), "removed": shortcode }))
}

async fn delete(s: &Session, args: &Args<'_>) -> OpResult {
    let target = Target::find(s, args).await?;
    let found = target.load(s).await?;
    if found.is_empty() {
        return Err(OpError::new("not_found", format!("there is no pack `{}`", target.id())));
    }
    for (kind, _) in found {
        // State cannot be deleted, only emptied.
        target.store(s, kind, &json!({})).await?;
    }
    Ok(json!({ "pack": target.id(), "deleted": true }))
}

/// Offers a pack of one room in all rooms, or stops that.
async fn enable(s: &Session, args: &Args<'_>) -> OpResult {
    args.unrestricted()?;
    let on = !args.flag("stop");
    let (room, key) = match args.need("pack")?.split_once('/') {
        // A pack can be disabled after its room was left.
        Some((room, key)) if !on && <&RoomId>::try_from(room).is_ok() => {
            (room.to_owned(), key.to_owned())
        }
        _ => match Target::find(s, args).await? {
            Target::User => {
                return Err(OpError::invalid("the pack of your account is there in every room"));
            }
            Target::Room { room, key } => (room.room_id().to_string(), key),
        },
    };
    let mut changed = false;
    for (at, kind) in ENABLED.into_iter().enumerate() {
        let known = account_data(s, kind).await?;
        // The older name only where some client uses it.
        if known.is_none() && at > 0 {
            continue;
        }
        let mut content = known.unwrap_or_else(|| json!({ "rooms": {} }));
        if set_enabled(&mut content, &room, &key, on) {
            set_account_data(s, kind, &content).await?;
            changed = true;
        }
    }
    let id = format!("{room}/{key}");
    Ok(json!({ "pack": id, "enabled": on, "changed": changed }))
}

/// Whether anything had to be changed.
fn set_enabled(content: &mut Value, room: &str, key: &str, on: bool) -> bool {
    if content["rooms"][room][key].is_object() == on {
        return false;
    }
    if !content["rooms"].is_object() {
        content["rooms"] = json!({});
    }
    if on {
        if !content["rooms"][room].is_object() {
            content["rooms"][room] = json!({});
        }
        content["rooms"][room][key] = json!({});
    } else if let Some(keys) = content["rooms"][room].as_object_mut() {
        keys.remove(key);
        if keys.is_empty()
            && let Some(rooms) = content["rooms"].as_object_mut()
        {
            rooms.remove(room);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(id: &str, name: &str, url: &str) -> Pack {
        let content =
            json!({ "pack": { "display_name": name }, "images": { "cat": { "url": url } } });
        parse(id, "room", "Room", &content).unwrap()
    }

    #[test]
    fn packs_are_read_as_far_as_they_make_sense() {
        let content = json!({ "pack": { "usage": ["emoticon"] }, "images": {
            "ok": { "url": "mxc://hs/1", "body": "fine" },
            "both": { "url": "mxc://hs/2", "usage": ["sticker"] },
            "tracker": { "url": "https://evil/x.png" },
            "broken": 7,
        } });
        let got = parse("!r:hs/k", "room", "Room", &content).unwrap();
        assert_eq!((got.name.as_str(), got.images.len()), ("Room", 2));
        assert_eq!((got.images[0].shortcode.as_str(), got.images[0].sticker), ("both", true));
        assert_eq!(
            (got.images[1].text(), got.images[1].sticker, got.images[1].emoji),
            ("fine", false, true)
        );
        // A deleted pack is an empty one.
        assert!(parse("!r:hs/k", "room", "Room", &json!({})).is_none());
    }

    #[test]
    fn an_image_is_never_guessed_between_packs() {
        let packs = [pack("a", "A", "mxc://hs/1"), pack("b", "B", "mxc://hs/2")];
        assert_eq!(pick(&packs, "cat", None, true).unwrap_err().code, "ambiguous");
        assert_eq!(pick(&packs, "cat", Some("B"), true).unwrap().url, "mxc://hs/2");
        assert_eq!(pick(&packs, "cat", Some("a"), true).unwrap().url, "mxc://hs/1");
        assert_eq!(pick(&packs, "dog", None, true).unwrap_err().code, "not_found");
        let same = [pack("a", "A", "mxc://hs/1"), pack("b", "B", "mxc://hs/1")];
        assert!(pick(&same, "cat", None, false).is_ok());
    }

    #[test]
    fn emoji_go_into_the_text_but_not_into_tags() {
        let mut image = pack("a", "A", "mxc://hs/1").images.remove(0);
        image.body = Some("a \"cat\"".into());
        let got = with_emoji(r#"<a href="x:cat:">hi :cat:</a> :cat:"#, &[image.clone()]).unwrap();
        assert_eq!(got.matches("<img data-mx-emoticon").count(), 2);
        assert!(got.starts_with(r#"<a href="x:cat:">"#) && got.contains("a &quot;cat&quot;"));
        assert!(with_emoji("nothing here", &[image]).is_err());
    }

    #[test]
    fn packs_are_enabled_and_disabled_without_touching_others() {
        let mut content = json!({ "rooms": { "!a:hs": { "": {} } }, "other": 1 });
        assert!(set_enabled(&mut content, "!a:hs", "k", true));
        assert!(!set_enabled(&mut content, "!a:hs", "k", true));
        assert_eq!(enabled_in(&content).len(), 2);
        assert!(set_enabled(&mut content, "!a:hs", "", false));
        assert!(set_enabled(&mut content, "!a:hs", "k", false));
        assert_eq!(content, json!({ "rooms": {}, "other": 1 }));
        assert!(!set_enabled(&mut content, "!a:hs", "k", false));
    }

    #[test]
    fn names_become_plain_keys() {
        assert_eq!(slug("My  Cats & Dögs!"), "my-cats-d-gs");
        assert_eq!(slug("🐱"), "pack");
        assert!(is_shortcode("blob-cat_1") && !is_shortcode("a b") && !is_shortcode(""));
        assert!(!is_shortcode(&"x".repeat(101)) && !is_shortcode("katzenbär"));
    }

    #[test]
    fn a_sticker_can_answer_and_go_into_a_thread() {
        let id = |id: &str| Some(OwnedEventId::try_from(id).unwrap());
        assert_eq!(relates_to(None, None), None);
        assert_eq!(relates_to(id("$1"), None).unwrap()["m.in_reply_to"]["event_id"], "$1");
        let threaded = relates_to(None, id("$r")).unwrap();
        assert_eq!(
            (&threaded["event_id"], &threaded["is_falling_back"]),
            (&json!("$r"), &json!(true))
        );
    }
}
