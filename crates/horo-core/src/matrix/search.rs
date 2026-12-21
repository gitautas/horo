//! Message search over everything this device has, and the history it hasn't
//! fetched yet.
//!
//! There's no index on disk: the SDK's event store already keeps every message
//! the app has seen, encrypted, and is wiped with the session. A search reads a
//! room's messages out of it once, holds them in memory while the search is
//! open, and matches by substring, so half a word, a file name or a language
//! without spaces all work.
//!
//! What the store lacks is history nobody has scrolled to. [`Search::fetch_older`]
//! walks rooms back a page at a time ([`matrix_sdk::Room::messages`] saves what
//! it fetches in the same store) and remembers how far it got, so no page is
//! fetched twice, across restarts too.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use futures_util::{StreamExt, stream};
use matrix_sdk::{
    Room, RoomMemberships,
    event_cache::RoomEventCacheGenericUpdate,
    room::MessagesOptions,
    ruma::{EventId, OwnedRoomId, RoomId, UInt, UserId},
};
use matrix_sdk_base::event_cache::store::{EventCacheStoreLockGuard, EventCacheStoreLockState};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast};

use super::{MatrixCore, rooms::strip_reply_fallback};
use crate::error::{Error, Result};

/// The event types worth searching.
const SEARCHED: [&str; 4] = ["m.room.message", "m.sticker", "org.matrix.msc3381.poll.start", "m.poll.start"];
/// How many rooms are read, or fetched from, at once.
const AT_ONCE: usize = 4;
const PAGE: u32 = 100;
/// A room whose history can't be fetched this many times is given up on
/// until the next search.
const MAX_FAILURES: u32 = 3;
/// How much of a message a result shows around its first match, in characters.
const SNIPPET_BEFORE: usize = 40;
const SNIPPET_LEN: usize = 220;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Image,
    Video,
    Audio,
    File,
    Sticker,
    Poll,
}

/// What to look for. Everything set has to hold; text is lowercase.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    /// Each somewhere in the message (or its file name).
    pub terms: Vec<String>,
    /// Part of the sender's name or ID.
    pub from: Option<String>,
    pub mentions: Option<String>,
    /// Any of these; empty is every kind.
    pub kinds: Vec<Kind>,
    pub has_link: bool,
    /// Milliseconds since the epoch: at or after, and strictly before.
    pub since: Option<u64>,
    pub until: Option<u64>,
}

impl Query {
    pub fn is_empty(&self) -> bool {
        *self == Query::default()
    }

    fn matches(&self, message: &Message, timestamp: u64, names: &HashMap<String, String>) -> bool {
        if !self.kinds.is_empty() && !self.kinds.contains(&message.kind) {
            return false;
        }
        if self.since.is_some_and(|t| timestamp < t) || self.until.is_some_and(|t| timestamp >= t) {
            return false;
        }
        if let Some(who) = &self.from
            && !message.sender.to_lowercase().contains(who)
            && !names.get(&message.sender).is_some_and(|n| n.to_lowercase().contains(who))
        {
            return false;
        }
        let text = &message.lower;
        self.mentions.as_ref().is_none_or(|who| text.contains(who.as_str()))
            && (!self.has_link || ["https://", "http://", "www."].iter().any(|l| text.contains(l)))
            && self.terms.iter().all(|t| text.contains(t.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub room_id: String,
    pub event_id: String,
    pub sender: String,
    pub sender_name: Option<String>,
    pub timestamp: u64,
    pub kind: Kind,
    pub snippet: String,
    /// The matched parts of `snippet`, in bytes: in order, not overlapping.
    pub matched: Vec<Range<usize>>,
}

#[derive(Debug, Clone, Default)]
pub struct Results {
    /// The newest first, at most as many as were asked for.
    pub hits: Vec<Hit>,
    /// How many there are in all.
    pub total: usize,
}

/// How far fetching older history has come, after a step of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Rooms with all their history here, out of all of them.
    pub complete: usize,
    pub rooms: usize,
    /// Rooms given up on.
    pub failed: usize,
    /// The step brought messages a search may now find.
    pub found_messages: bool,
    /// Nothing is left to fetch.
    pub finished: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Message {
    event_id: String,
    sender: String,
    timestamp: u64,
    kind: Kind,
    body: String,
    lower: String,
}

/// One room's messages, edits applied. Adding an event again changes nothing.
#[derive(Debug, Default)]
struct RoomMessages {
    messages: HashMap<String, Message>,
    /// The newest edit of each message by each sender, seen before or after
    /// it. By sender, as someone else's edit counts for nothing and mustn't
    /// hide the author's.
    edits: HashMap<String, HashMap<String, Message>>,
    names: HashMap<String, String>,
    /// Senders the account ignores, whose messages aren't shown.
    ignored: HashSet<String>,
}

/// An event, as little of it as a search needs. A redacted one has no body.
#[derive(Deserialize)]
struct RawEvent {
    #[serde(rename = "type")]
    kind: String,
    event_id: String,
    sender: String,
    origin_server_ts: u64,
    content: RawContent,
}

#[derive(Deserialize)]
struct RawContent {
    msgtype: Option<String>,
    body: Option<String>,
    filename: Option<String>,
    info: Option<RawInfo>,
    #[serde(rename = "m.relates_to")]
    relates_to: Option<serde_json::Value>,
    #[serde(rename = "m.new_content")]
    new_content: Option<Box<RawContent>>,
    #[serde(rename = "org.matrix.msc3381.poll.start", alias = "m.poll")]
    poll: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawInfo {
    mimetype: Option<String>,
}

impl RawContent {
    fn text(&self, event_type: &str) -> Option<(Kind, String)> {
        if let Some(poll) = &self.poll {
            return poll_text(poll).map(|text| (Kind::Poll, text));
        }
        let body = self.body.as_deref()?;
        if event_type == "m.sticker" {
            return Some((Kind::Sticker, body.to_owned()));
        }
        let mime = self.info.as_ref().and_then(|i| i.mimetype.as_deref()).unwrap_or_default();
        let kind = match self.msgtype.as_deref()? {
            "m.text" | "m.notice" | "m.emote" => {
                let is_reply = self.relates_to.as_ref().is_some_and(|r| r.get("m.in_reply_to").is_some());
                let body = if is_reply { strip_reply_fallback(body) } else { body };
                return Some((Kind::Text, body.to_owned()));
            }
            "m.image" => Kind::Image,
            "m.video" => Kind::Video,
            "m.audio" => Kind::Audio,
            "m.file" if mime.starts_with("image/") => Kind::Image,
            "m.file" if mime.starts_with("video/") => Kind::Video,
            "m.file" if mime.starts_with("audio/") => Kind::Audio,
            "m.file" => Kind::File,
            _ => return None,
        };
        // With a separate file name, the body is a caption.
        Some((kind, match self.filename.as_deref() {
            Some(name) if name != body => format!("{body}\n{name}"),
            _ => body.to_owned(),
        }))
    }

    fn edits(&self) -> Option<&str> {
        let relation = self.relates_to.as_ref()?;
        (relation.get("rel_type")?.as_str()? == "m.replace").then(|| relation.get("event_id")?.as_str())?
    }
}

/// A poll's question and answers, stable or as MSC3381 wrote them.
fn poll_text(poll: &serde_json::Value) -> Option<String> {
    let text = |v: &serde_json::Value| {
        let plain = v.get("org.matrix.msc1767.text").or_else(|| v.get("body")).and_then(|t| t.as_str());
        let stable = || v.pointer("/m.text/0/body").and_then(|t| t.as_str());
        plain.or_else(stable).map(str::to_owned)
    };
    let answers = poll.get("answers").and_then(|a| a.as_array()).into_iter().flatten().filter_map(text);
    Some(std::iter::once(text(poll.get("question")?)?).chain(answers).collect::<Vec<_>>().join("\n"))
}

impl RoomMessages {
    /// Take in one event's JSON; whether it's a message not seen before.
    fn add(&mut self, json: &str) -> bool {
        let Ok(event) = serde_json::from_str::<RawEvent>(json) else { return false };
        if !SEARCHED.contains(&event.kind.as_str()) {
            return false;
        }
        let edited = event.content.edits().map(str::to_owned);
        let content = if edited.is_some() { event.content.new_content.as_deref() } else { Some(&event.content) };
        let Some((kind, body)) = content.and_then(|c| c.text(&event.kind)) else { return false };
        let message = Message {
            lower: body.to_lowercase(),
            event_id: event.event_id,
            sender: event.sender,
            timestamp: event.origin_server_ts,
            kind,
            body,
        };
        match edited {
            Some(original) => {
                let edits = self.edits.entry(original).or_default();
                let newer = edits.get(&message.sender).is_none_or(|e| (e.timestamp, &e.event_id) < (message.timestamp, &message.event_id));
                if newer {
                    edits.insert(message.sender.clone(), message);
                }
                newer
            }
            None => self.messages.insert(message.event_id.clone(), message).is_none(),
        }
    }

    /// Every message as it reads now, by its original ID and time. An edit
    /// counts only from who wrote the message.
    fn current(&self) -> impl Iterator<Item = (&Message, &Message)> {
        self.messages.values().filter(|m| !self.ignored.contains(&m.sender)).map(|original| {
            let edit = self.edits.get(&original.event_id).and_then(|by| by.get(&original.sender));
            (original, edit.unwrap_or(original))
        })
    }

    fn find(&self, room_id: &RoomId, query: &Query, into: &mut Vec<Hit>) {
        for (original, now) in self.current() {
            if !query.matches(now, original.timestamp, &self.names) {
                continue;
            }
            let (snippet, matched) = snippet(&now.body, &query.terms);
            into.push(Hit {
                room_id: room_id.to_string(),
                event_id: original.event_id.clone(),
                sender_name: self.names.get(&original.sender).cloned(),
                sender: original.sender.clone(),
                timestamp: original.timestamp,
                kind: now.kind,
                snippet,
                matched,
            });
        }
    }
}

/// The part of `body` around the first match on one line, and where in it
/// the terms are.
fn snippet(body: &str, terms: &[String]) -> (String, Vec<Range<usize>>) {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = matches_in(&flat, terms).first().map_or(0, |r| r.start);
    let chars_before = flat[..first].chars().count();
    let skip = chars_before.saturating_sub(SNIPPET_BEFORE);
    let mut out: String = if skip > 0 { "…".into() } else { String::new() };
    out.extend(flat.chars().skip(skip).take(SNIPPET_LEN));
    if flat.chars().count() > skip + SNIPPET_LEN {
        out.push('…');
    }
    let matched = matches_in(&out, terms);
    (out, matched)
}

fn matches_in(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    // Lowercasing can change a letter's length ("İ"), so keep where each
    // lowercase byte came from.
    let (mut lower, mut from) = (String::new(), Vec::new());
    for (at, ch) in text.char_indices() {
        for l in ch.to_lowercase() {
            lower.push(l);
            from.resize(lower.len(), at..at + ch.len_utf8());
        }
    }
    let mut found: Vec<Range<usize>> = terms
        .iter()
        .filter(|t| !t.is_empty())
        .flat_map(|t| lower.match_indices(t.as_str()).map(|(at, m)| from[at].start..from[at + m.len() - 1].end).collect::<Vec<_>>())
        .collect();
    found.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for r in found {
        match merged.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}

/// A run of history fetched without a hole: from `head`, the newest event in
/// it, back to where `from` continues.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Run {
    head: Option<String>,
    from: Option<String>,
}

/// What of a room's history has been fetched, kept in the SDK's state store.
///
/// Messages that came while the app was away can leave a hole above what was
/// fetched before, so each new look at a room starts another run from its end;
/// when that reaches the head of the run before, the two become one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Fetched {
    /// Newest first.
    runs: Vec<Run>,
    /// The oldest run goes back to the room's beginning.
    reached_start: bool,
    /// The room's recency when the newest run began.
    stamp: Option<u64>,
}

impl Fetched {
    fn complete(&self) -> bool {
        self.reached_start && self.runs.len() == 1
    }

    /// Start again from the room's end, if it moved on since the last look.
    fn begin(&mut self, stamp: Option<u64>) {
        if self.runs.is_empty() || stamp != self.stamp {
            // A run that never fetched anything has nothing to join up with.
            self.runs.retain(|r| r.head.is_some());
            self.runs.insert(0, Run::default());
            self.stamp = stamp;
        }
    }

    /// Fold in a page fetched from `runs[0].from`.
    fn page(&mut self, event_ids: &[String], end: Option<String>) {
        let run = &mut self.runs[0];
        if run.head.is_none() {
            run.head = event_ids.first().cloned();
        }
        let joins = self.runs.get(1).and_then(|r| r.head.as_ref()).is_some_and(|head| event_ids.contains(head));
        if joins {
            self.runs[0].from = self.runs.remove(1).from;
        } else if end.is_none() || (event_ids.is_empty() && end == self.runs[0].from) {
            self.runs.truncate(1);
            self.runs[0].from = None;
            self.reached_start = true;
        } else {
            self.runs[0].from = end;
        }
    }
}

fn fetched_key(room_id: &RoomId) -> Vec<u8> {
    format!("horo.search.fetched.{room_id}").into_bytes()
}

/// A room being walked back in this search.
#[derive(Debug, Default)]
struct Walk {
    fetched: Fetched,
    pages: u32,
    failures: u32,
}

/// An open search. Dropping it forgets the messages it read; what it fetched
/// stays in the store.
pub struct Search {
    core: Arc<MatrixCore>,
    rooms: Mutex<HashMap<OwnedRoomId, RoomMessages>>,
    /// Says which rooms' stored events changed, by sync or late decryption.
    changes: Mutex<broadcast::Receiver<RoomEventCacheGenericUpdate>>,
    walks: Mutex<HashMap<OwnedRoomId, Walk>>,
}

impl Search {
    pub fn new(core: Arc<MatrixCore>) -> Search {
        let changes = Mutex::new(core.client.event_cache().subscribe_to_room_generic_updates());
        Search { core, rooms: Default::default(), changes, walks: Default::default() }
    }

    /// The rooms searched: `scope`, or every joined one.
    fn scope(&self, scope: Option<&RoomId>) -> Vec<Room> {
        match scope {
            Some(id) => self.core.client.get_room(id).into_iter().collect(),
            None => self.core.client.joined_rooms().into_iter().filter(|r| !r.is_space()).collect(),
        }
    }

    pub async fn find(&self, query: &Query, scope: Option<&RoomId>, limit: usize) -> Result<Results> {
        if query.is_empty() {
            return Ok(Results::default());
        }
        let rooms = self.scope(scope);
        let mut loaded = self.rooms.lock().await;
        self.forget_changed(&mut loaded).await;
        let missing: Vec<_> = rooms.iter().filter(|r| !loaded.contains_key(r.room_id())).cloned().collect();
        let mut reads = stream::iter(missing).map(|room| async move { (room.room_id().to_owned(), self.read(&room).await) }).buffer_unordered(AT_ONCE);
        while let Some((id, read)) = reads.next().await {
            match read {
                Ok(messages) => {
                    loaded.insert(id, messages);
                }
                Err(e) => tracing::warn!("search: reading {id}: {e}"),
            }
        }
        let mut hits = Vec::new();
        for room in &rooms {
            if let Some(messages) = loaded.get(room.room_id()) {
                messages.find(room.room_id(), query, &mut hits);
            }
        }
        let total = hits.len();
        hits.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.event_id.cmp(&a.event_id)));
        hits.truncate(limit);
        Ok(Results { hits, total })
    }

    async fn forget_changed(&self, loaded: &mut HashMap<OwnedRoomId, RoomMessages>) {
        use broadcast::error::TryRecvError;

        let mut changes = self.changes.lock().await;
        loop {
            match changes.try_recv() {
                Ok(change) => {
                    loaded.remove(&change.room_id);
                }
                Err(TryRecvError::Lagged(_)) => loaded.clear(),
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }

    async fn store(&self) -> Result<EventCacheStoreLockGuard> {
        // One process holds the store (see `auth.rs`), so nobody else can
        // have changed it: dirty or not is the same here.
        match self.core.client.event_cache_store().lock().await.map_err(|e| Error::Other(e.to_string()))? {
            EventCacheStoreLockState::Clean(guard) | EventCacheStoreLockState::Dirty(guard) => Ok(guard),
        }
    }

    async fn read(&self, room: &Room) -> Result<RoomMessages> {
        let store = self.store().await?;
        let mut messages = RoomMessages::default();
        for kind in SEARCHED {
            let events = store.get_room_events(room.room_id(), Some(kind), None).await.map_err(|e| Error::Other(e.to_string()))?;
            for event in events {
                messages.add(event.raw().json().get());
            }
        }
        let senders = messages.messages.values().map(|m| m.sender.clone()).collect();
        messages.ignored = self.ignored(senders).await;
        // Those who left too: their messages are still here.
        for member in room.members_no_sync(RoomMemberships::all()).await.unwrap_or_default() {
            if let Some(name) = member.display_name() {
                messages.names.insert(member.user_id().to_string(), name.to_owned());
            }
        }
        Ok(messages)
    }

    async fn ignored(&self, senders: HashSet<String>) -> HashSet<String> {
        let mut ignored = HashSet::new();
        for sender in senders {
            if let Ok(id) = UserId::parse(&sender)
                && self.core.client.is_user_ignored(&id).await
            {
                ignored.insert(sender);
            }
        }
        ignored
    }

    /// Fetch one more page of history for a few of the rooms that aren't
    /// complete, the least fetched and most recently active first.
    pub async fn fetch_older(&self, scope: Option<&RoomId>) -> Result<Progress> {
        let rooms = self.scope(scope);
        let mut walks = self.walks.lock().await;
        for room in &rooms {
            if !walks.contains_key(room.room_id()) {
                let fetched = self.begin(room).await?;
                walks.insert(room.room_id().to_owned(), Walk { fetched, ..Walk::default() });
            }
        }
        let mut next: Vec<&Room> = rooms
            .iter()
            .filter(|r| walks.get(r.room_id()).is_some_and(|w| !w.fetched.complete() && w.failures < MAX_FAILURES))
            .collect();
        next.sort_by_key(|r| (walks[r.room_id()].pages, std::cmp::Reverse(recency(r))));
        let pages: Vec<_> = next
            .into_iter()
            .take(AT_ONCE)
            .map(|room| {
                let mut options = MessagesOptions::backward();
                options.from = walks[room.room_id()].fetched.runs[0].from.clone();
                options.limit = UInt::from(PAGE);
                async move { (room, room.messages(options).await) }
            })
            .collect();
        let fetched: Vec<_> = stream::iter(pages).buffer_unordered(AT_ONCE).collect().await;

        let mut found_messages = false;
        for (room, page) in fetched {
            let Some(walk) = walks.get_mut(room.room_id()) else { continue };
            let page = match page {
                Ok(page) => page,
                Err(e) => {
                    tracing::warn!("search: fetching history of {}: {e}", room.room_id());
                    walk.failures += 1;
                    continue;
                }
            };
            walk.failures = 0;
            walk.pages += 1;
            let ids: Vec<String> = page.chunk.iter().filter_map(|e| e.event_id()).map(|id| id.to_string()).collect();
            walk.fetched.page(&ids, page.end);
            let saved = serde_json::to_vec(&walk.fetched)?;
            self.core.client.state_store().set_custom_value_no_read(&fetched_key(room.room_id()), saved).await.map_err(|e| Error::Other(e.to_string()))?;
            // Into what's already read too: reading a big room again for
            // every page of it would take longer and longer. A room not read
            // yet has them in the store.
            let ignored = self.ignored(page.chunk.iter().filter_map(|e| e.sender()).map(|s| s.to_string()).collect()).await;
            match self.rooms.lock().await.get_mut(room.room_id()) {
                Some(messages) => {
                    messages.ignored.extend(ignored);
                    for event in &page.chunk {
                        found_messages |= messages.add(event.raw().json().get());
                    }
                }
                None => found_messages |= !page.chunk.is_empty(),
            }
        }

        let states = || rooms.iter().filter_map(|r| walks.get(r.room_id()));
        let complete = states().filter(|w| w.fetched.complete()).count();
        let failed = states().filter(|w| !w.fetched.complete() && w.failures >= MAX_FAILURES).count();
        Ok(Progress { complete, rooms: rooms.len(), failed, found_messages, finished: complete + failed == rooms.len() })
    }

    /// Where fetching this room's history left off, if what it fetched is
    /// still in the store: the SDK can clear that by itself.
    async fn begin(&self, room: &Room) -> Result<Fetched> {
        let saved = self.core.client.state_store().get_custom_value(&fetched_key(room.room_id())).await.map_err(|e| Error::Other(e.to_string()))?;
        let mut fetched: Fetched = saved.and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        let head = fetched.runs.iter().find_map(|r| r.head.as_deref()).and_then(|id| EventId::parse(id).ok());
        if let Some(head) = head {
            let kept = self.store().await?.find_event(room.room_id(), &head).await.map_err(|e| Error::Other(e.to_string()))?;
            if kept.is_none() {
                fetched = Fetched::default();
            }
        }
        fetched.begin(recency(room));
        Ok(fetched)
    }
}

fn recency(room: &Room) -> Option<u64> {
    room.recency_stamp().map(u64::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, sender: &str, ts: u64, content: serde_json::Value) -> String {
        serde_json::json!({ "type": "m.room.message", "event_id": id, "sender": sender, "origin_server_ts": ts, "content": content }).to_string()
    }

    fn text(id: &str, ts: u64, body: &str) -> String {
        event(id, "@ann:x", ts, serde_json::json!({ "msgtype": "m.text", "body": body }))
    }

    fn edit(id: &str, sender: &str, ts: u64, of: &str, body: &str) -> String {
        event(id, sender, ts, serde_json::json!({
            "msgtype": "m.text", "body": format!("* {body}"),
            "m.new_content": { "msgtype": "m.text", "body": body },
            "m.relates_to": { "rel_type": "m.replace", "event_id": of },
        }))
    }

    fn find(room: &RoomMessages, query: Query) -> Vec<Hit> {
        let mut hits = Vec::new();
        room.find(<&RoomId>::try_from("!r:x").unwrap(), &query, &mut hits);
        hits.sort_by_key(|h| h.timestamp);
        hits
    }

    fn terms(words: &[&str]) -> Query {
        Query { terms: words.iter().map(|w| w.to_string()).collect(), ..Query::default() }
    }

    #[test]
    fn part_of_a_word_matches_in_any_language() {
        let mut room = RoomMessages::default();
        room.add(&text("$1", 1, "Žalgiris laimėjo"));
        room.add(&text("$2", 2, "今日は天気がいい"));
        assert_eq!(find(&room, terms(&["žalg"])).len(), 1);
        assert_eq!(find(&room, terms(&["天気"])).len(), 1);
        assert_eq!(find(&room, terms(&["žalg", "天気"])).len(), 0);
    }

    #[test]
    fn a_message_is_found_as_it_reads_now() {
        let mut room = RoomMessages::default();
        // The edits before what they edit, as going back in time meets them.
        room.add(&edit("$4", "@eve:x", 9, "$1", "forged"));
        room.add(&edit("$3", "@ann:x", 3, "$1", "third"));
        room.add(&edit("$2", "@ann:x", 2, "$1", "second"));
        assert!(room.add(&text("$1", 1, "first")));
        assert!(!room.add(&text("$1", 1, "first")), "added twice");
        assert!(find(&room, terms(&["first"])).is_empty());
        assert!(find(&room, terms(&["second"])).is_empty());
        assert!(find(&room, terms(&["forged"])).is_empty());
    }

    #[test]
    fn deleted_messages_and_calls_are_not_found() {
        let mut room = RoomMessages::default();
        assert!(!room.add(&event("$1", "@ann:x", 1, serde_json::json!({}))));
        assert!(!room.add(&event("$2", "@ann:x", 1, serde_json::json!({ "msgtype": "m.key.verification.request", "body": "verify" }))));
    }

    #[test]
    fn filters_narrow_by_sender_kind_and_time() {
        let mut room = RoomMessages::default();
        room.names.insert("@ann:x".into(), "Ąžuolas".into());
        room.add(&text("$1", 10, "see https://horo.example"));
        room.add(&event("$2", "@bob:x", 20, serde_json::json!({ "msgtype": "m.image", "body": "our cat", "filename": "IMG_1.png" })));
        room.add(&event("$3", "@bob:x", 30, serde_json::json!({ "msgtype": "m.file", "body": "song.ogg", "info": { "mimetype": "audio/ogg" } })));
        let ids = |q| find(&room, q).into_iter().map(|h| h.event_id).collect::<Vec<_>>();
        assert_eq!(ids(Query { from: Some("ąžu".into()), ..Query::default() }), ["$1"]);
        assert_eq!(ids(Query { from: Some("bob".into()), ..Query::default() }), ["$2", "$3"]);
        assert_eq!(ids(Query { has_link: true, ..Query::default() }), ["$1"]);
        assert_eq!(ids(Query { kinds: vec![Kind::Audio], ..Query::default() }), ["$3"]);
        assert_eq!(ids(terms(&["img_1"])), ["$2"], "by file name");
        assert_eq!(ids(Query { since: Some(10), until: Some(30), ..Query::default() }), ["$1", "$2"]);
    }

    #[test]
    fn a_reply_is_not_found_by_what_it_quotes() {
        let mut room = RoomMessages::default();
        room.add(&event("$1", "@ann:x", 1, serde_json::json!({
            "msgtype": "m.text", "body": "> <@bob:x> pineapple\n\nagreed",
            "m.relates_to": { "m.in_reply_to": { "event_id": "$0" } },
        })));
        assert!(find(&room, terms(&["pineapple"])).is_empty());
        assert_eq!(find(&room, terms(&["agreed"])).len(), 1);
    }

    #[test]
    fn polls_are_found_by_question_and_answer() {
        let mut room = RoomMessages::default();
        room.add(&serde_json::json!({
            "type": "org.matrix.msc3381.poll.start", "event_id": "$1", "sender": "@ann:x", "origin_server_ts": 1,
            "content": { "org.matrix.msc3381.poll.start": {
                "question": { "org.matrix.msc1767.text": "Lunch?" },
                "answers": [{ "id": "a", "org.matrix.msc1767.text": "Ramen" }],
            } },
        }).to_string());
        assert_eq!(find(&room, terms(&["ramen", "lunch"]))[0].kind, Kind::Poll);
    }

    #[test]
    fn a_snippet_shows_the_match_and_marks_it() {
        let long = format!("{}İstanbul trip, istanbul!{}", "a ".repeat(100), " b".repeat(200));
        let (snippet, matched) = snippet(&long, &["stanbul".into(), "tanb".into()]);
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert_eq!(matched.iter().map(|r| &snippet[r.clone()]).collect::<Vec<_>>(), ["stanbul", "stanbul"]);
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_later_look_only_fetches_what_is_new() {
        let mut f = Fetched::default();
        f.begin(Some(1));
        f.page(&ids(&["$5", "$4"]), Some("t4".into()));
        assert!(!f.complete());

        // The room moved on: from its end again, until the old run is met.
        f.begin(Some(2));
        f.page(&ids(&["$9", "$8"]), Some("t8".into()));
        assert_eq!(f.runs.len(), 2);
        f.page(&ids(&["$7", "$6", "$5"]), Some("t5".into()));
        assert_eq!(f.runs, [Run { head: Some("$9".into()), from: Some("t4".into()) }]);
        f.page(&ids(&["$3"]), None);
        assert!(f.complete());

        // Nothing new: still complete. Something new: one look settles it.
        f.begin(Some(2));
        assert!(f.complete());
        f.begin(Some(3));
        assert!(!f.complete());
        f.page(&ids(&["$10", "$9"]), Some("t9".into()));
        assert!(f.complete());
    }

    #[test]
    fn looks_cut_short_leave_no_hole() {
        let mut f = Fetched::default();
        for (stamp, id) in [(1, "$1"), (2, "$4"), (3, "$7")] {
            f.begin(Some(stamp));
            f.page(&ids(&[id]), Some(format!("before {id}")));
        }
        assert_eq!(f.runs.len(), 3);
        f.page(&ids(&["$5", "$4"]), Some("x".into()));
        assert_eq!(f.runs[0].from.as_deref(), Some("before $4"));
        // The start without meeting the last run: its head was deleted.
        f.page(&ids(&["$0"]), None);
        assert!(f.complete());
    }
}
