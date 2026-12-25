//! Open timelines, stream their diffs, and act on individual events.
//!
//! A timeline is opened when the user selects a room and closed when they leave
//! it. Threads get their own timeline keyed by `<room_id>|<thread_root>`, so a
//! thread panel and the main timeline can be open side by side.
//!
//! An old message opens with what was said around it, apart from the live
//! timeline: wherever a thread's root goes, [`around`] names that view.

use std::{sync::Arc, time::Duration};

use futures_util::{Stream, StreamExt, pin_mut};
use matrix_sdk::{
    config::RequestConfig,
    room::edit::EditedContent,
    ruma::{
        EventId, OwnedEventId, RoomId,
        events::{
            AnyMessageLikeEventContent,
            room::message::{
                MessageType, Relation, RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
                TextMessageEventContent,
            },
        },
    },
    send_queue::{LocalEchoContent, RoomSendQueue, SendHandle},
    store::QueuedRequestKind,
};
use matrix_sdk_ui::{
    eyeball_im::VectorDiff,
    timeline::{RoomExt, TimelineEventFocusThreadMode, TimelineEventItemId, TimelineFocus, TimelineItem, TimelineReadReceiptTracking},
};
use tokio::task::JoinHandle;

use crate::{
    dto::{
        Diff, EmoteRef, MentionRef, RoleMentionRef, SendOptions, StickerOptions, TimelineItemDto,
        TimelineUpdate, convert_timeline_item,
    },
    error::{Error, Result},
    events::{Event, Host, Refused, emit, spawn_typing_task},
    matrix::{MatrixCore, core::OpenTimeline},
    media_metadata::strip_location,
};

/// How many events a single "load older messages" step fetches.
pub const PAGE_SIZE: u16 = 40;

/// The view of a room around one message, to pass as a `thread_root`. (An
/// event ID starts with `$`, so this can't be mistaken for a thread.)
pub fn around(event_id: &str) -> String {
    format!("@{event_id}")
}

/// The message a view made by [`around`] is of; `None` for a real thread.
pub fn around_what(thread_root: &str) -> Option<&str> {
    thread_root.strip_prefix('@')
}

/// Key under which a timeline is stored. Threads are namespaced under their room.
pub fn timeline_key(room_id: &RoomId, thread_root: Option<&str>) -> String {
    match thread_root {
        Some(root) => format!("{room_id}|{root}"),
        None => room_id.to_string(),
    }
}

/// Open (or return the already-open) timeline for a room or thread.
///
/// Returns the current items so the UI can paint immediately; subsequent
/// changes arrive as `matrix://timeline` diffs.
pub async fn open(
    host: &Host,
    core: &Arc<MatrixCore>,
    room_id: &RoomId,
    thread_root: Option<String>,
) -> Result<Vec<TimelineItemDto>> {
    let key = timeline_key(room_id, thread_root.as_deref());
    let own_user = core.own_user_id()?;

    // Re-opening a timeline we already have is a no-op apart from re-reading the
    // current items: the stream task is still running and still emitting.
    if let Some(open) = core.timelines.lock().await.get(&key) {
        let items = open.timeline.items().await;
        return Ok(items.iter().map(|i| convert_timeline_item(i, &own_user)).collect());
    }

    if let Err(e) = take_back_refused(host, core, room_id).await {
        tracing::warn!("looking for refused edits in {room_id}: {e}");
    }

    // Sliding sync only carries ONE event per room in the list — that's the
    // sidebar preview, not a timeline. Subscribing tells the server this is the
    // room we're actually looking at, which raises the limit and pulls the
    // required state. Without this a freshly-restored session opens every room
    // showing a single message.
    core.room_list.subscribe_to_rooms(&[room_id]).await;

    let timeline = Arc::new(build(core, room_id, thread_root.as_deref()).await?);

    // Member profiles power avatars and display names on every message; without
    // this the first paint shows raw user IDs.
    timeline.fetch_members().await;

    let (initial, stream) = timeline.subscribe().await;

    // Claim the slot *before* spawning the task that emits.
    //
    // Two opens for the same key can be in flight at once: nothing waits for
    // one to finish, so flicking A → B → A starts a second while the first is
    // still building. The check at the top of this function was true when it
    // ran and is several awaits out of date by now, so both callers reach here
    // believing the timeline is theirs to create.
    //
    // The old order was spawn-then-insert. Both spawned, both streamed the same
    // room under the same key, and the UI applied every message twice — until
    // the second `insert` dropped the first `OpenTimeline` and aborted it. That
    // is why the duplicates were occasional, varied in number, and vanished on
    // restart: they were whatever landed inside the overlap, left behind in a
    // list nothing ever deduplicated.
    //
    // Spawning only after winning the slot means the loser never creates an
    // emitter at all. Subscribing first costs nothing — the stream buffers, so
    // no change between `subscribe` and `spawn` is missed.
    let lost_to = {
        let mut open = core.timelines.lock().await;
        match open.get(&key) {
            Some(existing) => Some(existing.timeline.clone()),
            None => {
                let task = follow(host, core, &key, stream)?;
                open.insert(key.clone(), OpenTimeline { timeline, task });
                None
            }
        }
    };

    // Lost the race. The timeline built above is dropped with nothing watching
    // it; the winner's is the one emitting, so report *its* items — ours could
    // already disagree with what the UI is about to be sent diffs against.
    if let Some(existing) = lost_to {
        let items = existing.items().await;
        return Ok(items.iter().map(|i| convert_timeline_item(i, &own_user)).collect());
    }

    let items: Vec<_> = initial.iter().map(|i| convert_timeline_item(i, &own_user)).collect();

    if let Err(e) = retry_refused_files(core, room_id).await {
        tracing::warn!("looking for refused files in {room_id}: {e}");
    }

    // Typing notices only matter for the room the user is actually looking at.
    if thread_root.is_none()
        && let Some(handle) = spawn_typing_task(host.clone(), core.clone(), room_id.to_owned())
    {
        core.tasks.lock().await.push(handle);
    }

    Ok(items)
}

/// Make the timeline of a room, of a thread in it, or [`around`] a message.
async fn build(core: &MatrixCore, room_id: &RoomId, thread_root: Option<&str>) -> Result<matrix_sdk_ui::Timeline> {
    let room = core.room(&room_id.to_owned())?;

    let focus = match thread_root {
        // In a thread, that thread; otherwise the room, its threads' replies
        // left out as in the live timeline.
        Some(root) if let Some(target) = around_what(root) => TimelineFocus::Event {
            target: EventId::parse(target)?,
            num_context_events: PAGE_SIZE,
            thread_mode: TimelineEventFocusThreadMode::Automatic { hide_threaded_events: true },
        },
        Some(root) => TimelineFocus::Thread { root_event_id: EventId::parse(root)? },
        // Threaded replies are hidden from the live timeline because we surface
        // them through the thread summary chip instead, as the design does.
        None => TimelineFocus::Live { hide_threaded_events: true },
    };

    let timeline = room
        .timeline_builder()
        .with_focus(focus)
        .track_read_marker_and_receipts(TimelineReadReceiptTracking::MessageLikeEvents)
        .build()
        .await?;
    Ok(timeline)
}

pub async fn close(core: &MatrixCore, room_id: &RoomId, thread_root: Option<&str>) -> Result<()> {
    let key = timeline_key(room_id, thread_root);
    // Dropping `OpenTimeline` aborts its stream task.
    core.timelines.lock().await.remove(&key);
    Ok(())
}

/// Close a room's timeline and every thread timeline inside it.
///
/// Thread timelines are keyed `<room>|<root>`, so the room's own key is the
/// prefix of all of them. Used when the room itself is going away and there's
/// nothing left for those streams to watch.
pub async fn close_all(core: &MatrixCore, room_id: &RoomId) {
    let prefix = format!("{room_id}|");
    let own = room_id.as_str();
    core.timelines
        .lock()
        .await
        .retain(|key, _| key != own && !key.starts_with(&prefix));
}

/// The timeline if it's open, and [`Error::NoTimeline`] if it isn't. To send
/// something new, use [`for_sending`].
async fn get(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
) -> Result<Arc<matrix_sdk_ui::Timeline>> {
    let key = timeline_key(room_id, thread_root);
    core.timelines
        .lock()
        .await
        .get(&key)
        .map(|open| open.timeline.clone())
        .ok_or_else(|| Error::NoTimeline(key))
}

/// The timeline to send through: the open one, or else one made for this send.
///
/// The composer is there before the room's timeline has opened, and a voice
/// message can finish after it's closed. What's sent waits in the room's own
/// queue, not in the timeline, so it goes out whatever happens to this one and
/// shows in any that's open or opens later.
async fn for_sending(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
) -> Result<Arc<matrix_sdk_ui::Timeline>> {
    match get(core, room_id, thread_root).await {
        Err(Error::NoTimeline(_)) => Ok(Arc::new(build(core, room_id, thread_root).await?)),
        found => found,
    }
}

fn convert_diff(
    diff: matrix_sdk_ui::eyeball_im::VectorDiff<Arc<TimelineItem>>,
    own_user: &matrix_sdk::ruma::OwnedUserId,
) -> Diff<TimelineItemDto> {
    let convert = |item: Arc<TimelineItem>| convert_timeline_item(&item, own_user);

    match diff {
        VectorDiff::Append { values } => {
            Diff::Append { values: values.into_iter().map(convert).collect() }
        }
        VectorDiff::Clear => Diff::Clear,
        VectorDiff::PushFront { value } => Diff::PushFront { value: convert(value) },
        VectorDiff::PushBack { value } => Diff::PushBack { value: convert(value) },
        VectorDiff::PopFront => Diff::PopFront,
        VectorDiff::PopBack => Diff::PopBack,
        VectorDiff::Insert { index, value } => Diff::Insert { index, value: convert(value) },
        VectorDiff::Set { index, value } => Diff::Set { index, value: convert(value) },
        VectorDiff::Remove { index } => Diff::Remove { index },
        VectorDiff::Truncate { length } => Diff::Truncate { length },
        VectorDiff::Reset { values } => {
            Diff::Reset { values: values.into_iter().map(convert).collect() }
        }
    }
}

// ---------------------------------------------------------------------------
// actions
// ---------------------------------------------------------------------------

fn build_message(options: &SendOptions) -> RoomMessageEventContent {
    let content = build_plain_message(options);
    let content = with_emotes(content, &options.emotes);
    with_mentions(content, &options.mentions, &options.role_mentions)
}

/// Make each mentioned name still in the text a pill (a `matrix.to` link)
/// and list who's in it in `m.mentions`, so their clients notify them.
///
/// Role mentions (`@RoleName`) expand all of the role's members into
/// `m.mentions.user_ids` so every Matrix client still notifies them.
fn with_mentions(
    mut content: RoomMessageEventContent,
    mentions: &[MentionRef],
    role_mentions: &[RoleMentionRef],
) -> RoomMessageEventContent {
    use matrix_sdk::ruma::{OwnedUserId, events::{Mentions, room::message::FormattedBody}};

    let (body, formatted) = match &content.msgtype {
        MessageType::Text(m) => (m.body.clone(), m.formatted.clone()),
        MessageType::Emote(m) => (m.body.clone(), m.formatted.clone()),
        MessageType::Notice(m) => (m.body.clone(), m.formatted.clone()),
        _ => return content,
    };
    let present: Vec<(&MentionRef, OwnedUserId)> = mentions
        .iter()
        .filter(|m| !m.name.is_empty() && find_word(&body, &m.name, 0).is_some())
        .filter_map(|m| OwnedUserId::try_from(m.user_id.as_str()).ok().map(|id| (m, id)))
        .collect();
    let present_roles: Vec<&RoleMentionRef> = role_mentions
        .iter()
        .filter(|r| !r.name.is_empty() && find_word(&body, &r.name, 0).is_some())
        .collect();
    if present.is_empty() && present_roles.is_empty() {
        return content;
    }

    if !present.is_empty() {
        let mut html = match &formatted {
            Some(f) => f.body.clone(),
            None => escape_html(&body),
        };
        // Longest first, so "Ann Lee" is linked before "Ann" could split it.
        let mut by_length: Vec<&(&MentionRef, OwnedUserId)> = present.iter().collect();
        by_length.sort_by_key(|(m, _)| std::cmp::Reverse(m.name.len()));
        for (mention, id) in by_length {
            html = link_name(&html, &escape_html(&mention.name), id.as_str());
        }
        let formatted = FormattedBody::html(html);
        match &mut content.msgtype {
            MessageType::Text(m) => m.formatted = Some(formatted),
            MessageType::Emote(m) => m.formatted = Some(formatted),
            MessageType::Notice(m) => m.formatted = Some(formatted),
            _ => {}
        }
    }

    let mut ids: Vec<OwnedUserId> = present.into_iter().map(|(_, id)| id).collect();
    for role in present_roles {
        for raw in &role.user_ids {
            if let Ok(id) = OwnedUserId::try_from(raw.as_str()) {
                ids.push(id);
            }
        }
    }
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return content;
    }
    content.add_mentions(Mentions::with_user_ids(ids))
}

/// Where `word` next appears in `text` from `from`, not inside a longer
/// word.
fn find_word(text: &str, word: &str, from: usize) -> Option<usize> {
    let mut at = from;
    while let Some(found) = text.get(at..)?.find(word) {
        let start = at + found;
        let end = start + word.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        let joined = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        if !joined(before) && !joined(after) {
            return Some(start);
        }
        at = start + word.chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// Wrap each whole-word `name` outside a tag (and outside an existing
/// link) in a link to `user_id`.
fn link_name(html: &str, name: &str, user_id: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut at = 0;
    let mut in_tag = false;
    let mut in_link = 0usize;
    while at < html.len() {
        let rest = &html[at..];
        let c = rest.chars().next().expect("at is a char boundary");
        if c == '<' {
            let lower = rest.get(..3).unwrap_or("").to_ascii_lowercase();
            if lower.starts_with("<a ") || lower == "<a>" {
                in_link += 1;
            } else if lower.starts_with("</a") {
                in_link = in_link.saturating_sub(1);
            }
            in_tag = true;
        }
        if !in_tag && in_link == 0 && rest.starts_with(name) && find_word(html, name, at) == Some(at) {
            out.push_str(&format!("<a href=\"https://matrix.to/#/{user_id}\">{name}</a>"));
            at += name.len();
            continue;
        }
        if in_tag && c == '>' {
            in_tag = false;
        }
        out.push(c);
        at += c.len_utf8();
    }
    out
}

fn build_plain_message(options: &SendOptions) -> RoomMessageEventContent {
    let body = &options.body;

    match options.msgtype.as_deref() {
        Some("m.emote") => {
            if options.markdown {
                RoomMessageEventContent::emote_markdown(body)
            } else {
                RoomMessageEventContent::emote_plain(body)
            }
        }
        Some("m.notice") => {
            if options.markdown {
                RoomMessageEventContent::notice_markdown(body)
            } else {
                RoomMessageEventContent::notice_plain(body)
            }
        }
        _ => {
            if options.markdown {
                RoomMessageEventContent::text_markdown(body)
            } else {
                RoomMessageEventContent::text_plain(body)
            }
        }
    }
}

/// Swap `:shortcode:` for `<img data-mx-emoticon>` in the formatted body.
///
/// This runs *after* the message is built, on the HTML rather than on what the
/// user typed, for two reasons: Markdown has already escaped everything, so an
/// emote can't be spelled out of a `<` someone typed; and a message keeps both
/// its formatting and its emotes instead of having to choose.
///
/// A message with no emotes in it comes back untouched — no formatted body is
/// invented for plain text that didn't need one.
fn with_emotes(
    mut content: RoomMessageEventContent,
    emotes: &[EmoteRef],
) -> RoomMessageEventContent {
    use matrix_sdk::ruma::events::room::message::FormattedBody;

    if emotes.is_empty() {
        return content;
    }

    // Only the text-ish message types have a formatted body to put emotes in.
    let (body, formatted) = match &content.msgtype {
        MessageType::Text(m) => (m.body.clone(), m.formatted.clone()),
        MessageType::Emote(m) => (m.body.clone(), m.formatted.clone()),
        MessageType::Notice(m) => (m.body.clone(), m.formatted.clone()),
        _ => return content,
    };

    // Without a formatted body there's nothing but the plain text, which has to
    // be escaped before it can carry markup.
    let source = match &formatted {
        Some(f) => f.body.clone(),
        None => escape_html(&body),
    };

    let Some(html) = substitute_emotes(&source, emotes) else {
        return content;
    };

    let formatted = FormattedBody::html(html);
    match &mut content.msgtype {
        MessageType::Text(m) => m.formatted = Some(formatted),
        MessageType::Emote(m) => m.formatted = Some(formatted),
        MessageType::Notice(m) => m.formatted = Some(formatted),
        _ => {}
    }

    content
}

/// Replace every `:shortcode:` outside a tag, or `None` if there were none.
///
/// Scanning past anything between `<` and `>` keeps a shortcode that happens to
/// appear inside an attribute — an autolinked URL, most plausibly — from being
/// rewritten into markup in the middle of a tag.
fn substitute_emotes(html: &str, emotes: &[EmoteRef]) -> Option<String> {
    let patterns: Vec<(String, &EmoteRef)> = emotes
        .iter()
        .filter(|emote| !emote.shortcode.is_empty() && emote.url.starts_with("mxc://"))
        .map(|emote| (format!(":{}:", emote.shortcode), emote))
        .collect();

    let mut out = String::with_capacity(html.len());
    let mut replaced = false;
    let mut in_tag = false;
    let mut at = 0;

    while at < html.len() {
        let c = html[at..].chars().next().expect("at is a char boundary");

        if in_tag {
            in_tag = c != '>';
            out.push(c);
            at += c.len_utf8();
            continue;
        }

        if c == '<' {
            in_tag = true;
            out.push(c);
            at += c.len_utf8();
            continue;
        }

        let matched = (c == ':')
            .then(|| patterns.iter().find(|(pattern, _)| html[at..].starts_with(pattern)))
            .flatten();

        match matched {
            Some((pattern, emote)) => {
                let code = &emote.shortcode;
                out.push_str(&format!(
                    "<img data-mx-emoticon height=\"32\" src=\"{}\" alt=\":{code}:\" title=\":{code}:\" />",
                    escape_html(&emote.url),
                ));
                at += pattern.len();
                replaced = true;
            }
            None => {
                out.push(c);
                at += c.len_utf8();
            }
        }
    }

    replaced.then_some(out)
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub async fn send(
    core: &MatrixCore,
    room_id: &RoomId,
    options: SendOptions,
) -> Result<()> {
    let timeline = for_sending(core, room_id, options.thread_root.as_deref()).await?;
    let content = build_message(&options);

    match &options.reply_to {
        Some(event_id) => {
            let event_id = EventId::parse(event_id)?;
            let mut reply = RoomMessageEventContentWithoutRelation::new(content.msgtype);
            reply.mentions = content.mentions;
            timeline.send_reply(reply, event_id).await?;
        }
        None => {
            timeline.send(content.into()).await?;
        }
    }

    Ok(())
}

/// Send `body` to any joined room, whichever is on screen.
///
/// An open room shows the message going out, or failing to, like any other. In
/// the rest nobody would see it fail, so this waits for the server to take it.
pub async fn forward(core: &MatrixCore, room_id: &RoomId, body: &str) -> Result<()> {
    let content = RoomMessageEventContent::text_markdown(body);
    if let Ok(timeline) = get(core, room_id, None).await {
        timeline.send(content.into()).await?;
        return Ok(());
    }
    // Encrypts if the room is encrypted. Retried as often as the send queue
    // does: by default a struggling server is asked again for 15 minutes.
    core.room(&room_id.to_owned())?.send(content).with_request_config(RequestConfig::short_retry()).await?;
    Ok(())
}

/// Send one image from a pack as an `m.sticker`.
///
/// Stickers are their own event type rather than an `m.image` message, which is
/// what makes other clients draw them small and without a filename. The URL is
/// the pack's — already on the server — so nothing is uploaded here.
pub async fn send_sticker(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    sticker: StickerOptions,
) -> Result<()> {
    use matrix_sdk::ruma::{
        MxcUri,
        events::{AnyMessageLikeEventContent, room::ImageInfo, sticker::StickerEventContent},
    };

    if !sticker.url.starts_with("mxc://") {
        return Err(Error::Other("that sticker isn't on this server".into()));
    }

    let timeline = for_sending(core, room_id, thread_root).await?;

    let mut info = ImageInfo::new();
    info.width = sticker.width.map(Into::into);
    info.height = sticker.height.map(Into::into);
    info.size = sticker.size.map(Into::into);
    info.mimetype = sticker.mimetype;

    let content = StickerEventContent::new(
        sticker.body,
        info,
        <&MxcUri>::from(sticker.url.as_str()).to_owned(),
    );

    timeline.send(AnyMessageLikeEventContent::Sticker(content)).await?;
    Ok(())
}

/// Start an interactive Matrix poll (MSC3381 `org.matrix.msc3381.poll.start`).
pub async fn send_poll(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    question: String,
    answers: Vec<String>,
) -> Result<()> {
    use matrix_sdk::ruma::events::{
        AnyMessageLikeEventContent,
        poll::unstable_start::{
            NewUnstablePollStartEventContent, UnstablePollAnswer, UnstablePollAnswers,
            UnstablePollStartContentBlock, UnstablePollStartEventContent,
        },
    };

    let poll_answers: Vec<UnstablePollAnswer> = answers
        .into_iter()
        .take(20)
        .enumerate()
        .map(|(i, text)| UnstablePollAnswer::new(format!("opt-{i}"), text))
        .collect();
    if poll_answers.len() < 2 {
        return Err(Error::Other("a poll needs at least 2 options".into()));
    }
    let fallback = format!(
        "{}\n{}",
        question,
        poll_answers.iter().enumerate().map(|(i, a)| format!("{}. {}", i + 1, a.text)).collect::<Vec<_>>().join("\n")
    );
    let answers = UnstablePollAnswers::try_from(poll_answers).map_err(|e| Error::Other(e.to_string()))?;
    let block = UnstablePollStartContentBlock::new(question, answers);
    let content = UnstablePollStartEventContent::New(NewUnstablePollStartEventContent::plain_text(fallback, block));
    let timeline = for_sending(core, room_id, thread_root).await?;
    timeline.send(AnyMessageLikeEventContent::UnstablePollStart(content)).await?;
    Ok(())
}

/// Cast (or change) our vote on an interactive Matrix poll.
pub async fn vote_poll(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    poll_event_id: &str,
    answer_id: String,
) -> Result<()> {
    use matrix_sdk::ruma::{
        OwnedEventId,
        events::{AnyMessageLikeEventContent, poll::unstable_response::UnstablePollResponseEventContent},
    };

    let event_id = OwnedEventId::try_from(poll_event_id).map_err(|e| Error::Other(e.to_string()))?;
    let content = UnstablePollResponseEventContent::new(vec![answer_id], event_id);
    let timeline = get(core, room_id, thread_root).await?;
    timeline.send(AnyMessageLikeEventContent::UnstablePollResponse(content)).await?;
    Ok(())
}

/// Close an interactive Matrix poll.
pub async fn end_poll(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    poll_event_id: &str,
    summary: String,
) -> Result<()> {
    use matrix_sdk::ruma::{
        OwnedEventId,
        events::{AnyMessageLikeEventContent, poll::unstable_end::UnstablePollEndEventContent},
    };

    let event_id = OwnedEventId::try_from(poll_event_id).map_err(|e| Error::Other(e.to_string()))?;
    let content = UnstablePollEndEventContent::new(summary, event_id);
    let timeline = get(core, room_id, thread_root).await?;
    timeline.send(AnyMessageLikeEventContent::UnstablePollEnd(content)).await?;
    Ok(())
}

pub async fn paginate_back(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
) -> Result<bool> {
    let timeline = get(core, room_id, thread_root).await?;
    // `true` means we've hit the start of the timeline.
    let mut reached_start = timeline.paginate_backwards(PAGE_SIZE).await?;
    // A thread nobody opened keeps the replies that came in live, and the SDK
    // takes a page of nothing but those for the thread's start. Without its
    // first message it isn't: ask for enough to reach past them.
    if reached_start
        && let Some(root) = thread_root.filter(|root| around_what(root).is_none())
        && timeline.item_by_event_id(&EventId::parse(root)?).await.is_none()
    {
        let known = u16::try_from(timeline.items().await.len()).unwrap_or(u16::MAX);
        reached_start = timeline.paginate_backwards(PAGE_SIZE.saturating_add(known)).await?;
    }
    Ok(reached_start)
}

/// Newer messages, for a view [`around`] an old one; `true` at the newest.
pub async fn paginate_forward(core: &MatrixCore, room_id: &RoomId, thread_root: Option<&str>) -> Result<bool> {
    Ok(get(core, room_id, thread_root).await?.paginate_forwards(PAGE_SIZE).await?)
}

pub async fn toggle_reaction(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    event_id: &str,
    key: &str,
) -> Result<bool> {
    let timeline = get(core, room_id, thread_root).await?;
    let item_id = TimelineEventItemId::EventId(EventId::parse(event_id)?);
    Ok(timeline.toggle_reaction(&item_id, key).await?)
}

pub async fn edit(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    event_id: &str,
    new_body: &str,
    markdown: bool,
) -> Result<()> {
    let timeline = get(core, room_id, thread_root).await?;
    let item_id = TimelineEventItemId::EventId(EventId::parse(event_id)?);

    let content = if markdown {
        RoomMessageEventContent::text_markdown(new_body)
    } else {
        RoomMessageEventContent::text_plain(new_body)
    };

    timeline
        .edit(
            &item_id,
            EditedContent::RoomMessage(RoomMessageEventContentWithoutRelation::new(
                content.msgtype,
            )),
        )
        .await?;
    Ok(())
}

pub async fn redact(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    event_id: &str,
    reason: Option<&str>,
) -> Result<()> {
    let timeline = get(core, room_id, thread_root).await?;
    let item_id = TimelineEventItemId::EventId(EventId::parse(event_id)?);
    timeline.redact(&item_id, reason).await?;
    Ok(())
}

/// Try a message that couldn't be sent again, now.
pub async fn retry_unsent(core: &MatrixCore, room_id: &RoomId, transaction_id: &str) -> Result<()> {
    let queue = core.room(&room_id.to_owned())?.send_queue();
    unsent(&queue, transaction_id).await?.unwedge().await.map_err(|e| Error::Other(e.to_string()))?;
    // Still off if it was the connection that failed.
    queue.set_enabled(true);
    Ok(())
}

/// Give up on a message that hasn't gone out, and go on with the next.
pub async fn remove_unsent(core: &MatrixCore, room_id: &RoomId, transaction_id: &str) -> Result<()> {
    let queue = core.room(&room_id.to_owned())?.send_queue();
    if !unsent(&queue, transaction_id).await?.abort().await.map_err(|e| Error::Other(e.to_string()))? {
        return Err(Error::Other(NOT_WAITING.into()));
    }
    queue.set_enabled(true);
    Ok(())
}

const NOT_WAITING: &str = "it isn't waiting to be sent any more";

/// A message still in a room's send queue, by its transaction ID: it has no
/// event ID until the server takes it.
async fn unsent(queue: &RoomSendQueue, transaction_id: &str) -> Result<SendHandle> {
    let (waiting, _) = queue.subscribe().await.map_err(|e| Error::Other(e.to_string()))?;
    waiting
        .into_iter()
        .find(|echo| echo.transaction_id.as_str() == transaction_id)
        .and_then(|echo| match echo.content {
            LocalEchoContent::Event { send_handle, .. } => Some(send_handle),
            _ => None,
        })
        .ok_or_else(|| Error::Other(NOT_WAITING.into()))
}

/// Take back what the server refused that isn't a message, and say so. There's
/// no row for it to fail on: an edit or a reaction would look like it went out.
pub async fn take_back_refused(host: &Host, core: &Arc<MatrixCore>, room_id: &RoomId) -> Result<()> {
    let queue = core.room(&room_id.to_owned())?.send_queue();
    let (waiting, _) = queue.subscribe().await.map_err(|e| Error::Other(e.to_string()))?;
    let mut outdated = Vec::new();
    for echo in waiting {
        let LocalEchoContent::Event { serialized_event, send_handle, send_error: Some(_) } = echo.content else { continue };
        let Ok(content) = serialized_event.deserialize() else { continue };
        let (what, target) = match content {
            AnyMessageLikeEventContent::Reaction(_) => (Refused::Reaction, None),
            AnyMessageLikeEventContent::UnstablePollResponse(_) => (Refused::Vote, None),
            AnyMessageLikeEventContent::UnstablePollEnd(end) => (Refused::PollEnd, Some(end.relates_to.event_id)),
            AnyMessageLikeEventContent::RoomMessage(RoomMessageEventContent { relates_to: Some(Relation::Replacement(edit)), .. }) => {
                (Refused::Edit, Some(edit.event_id))
            }
            _ => continue,
        };
        if send_handle.abort().await.map_err(|e| Error::Other(e.to_string()))? {
            outdated.extend(target);
            emit(host, Event::Refused { room_id: room_id.to_string(), what });
        }
    }
    reload(host, core, room_id, &outdated).await
}

/// Read the open timelines showing any of these messages anew. The SDK undoes
/// a reaction or a vote that's dropped, but goes on showing an edit or a
/// closed poll.
async fn reload(host: &Host, core: &Arc<MatrixCore>, room_id: &RoomId, outdated: &[OwnedEventId]) -> Result<()> {
    if outdated.is_empty() {
        return Ok(());
    }
    let own_user = core.own_user_id()?;
    let own_key = timeline_key(room_id, None);
    let open: Vec<_> = core.timelines.lock().await.iter().map(|(key, open)| (key.clone(), open.timeline.clone())).collect();
    for (key, old) in open {
        let thread_root = key.strip_prefix(&own_key).and_then(|rest| rest.strip_prefix('|'));
        if key != own_key && thread_root.is_none() {
            continue;
        }
        let mut shown = false;
        for id in outdated {
            shown |= old.item_by_event_id(id).await.is_some();
        }
        if !shown {
            continue;
        }
        let timeline = Arc::new(build(core, room_id, thread_root).await?);
        timeline.fetch_members().await;
        let (mut items, stream) = timeline.subscribe().await;
        let mut stream = Box::pin(stream);
        // As far back as the reader had gone, for them to stay where they are.
        let had = old.items().await;
        if let Some(oldest) = had.iter().find_map(|i| i.as_event()?.event_id()) {
            for _ in 0..had.len() / usize::from(PAGE_SIZE) + 2 {
                if items.iter().any(|i| i.as_event().and_then(|e| e.event_id()) == Some(oldest)) {
                    break;
                }
                let reached_start = timeline.paginate_backwards(PAGE_SIZE).await?;
                // A page shows up a moment after it's in.
                while let Ok(Some(diffs)) = tokio::time::timeout(Duration::from_millis(100), stream.next()).await {
                    diffs.into_iter().for_each(|diff| diff.apply(&mut items));
                }
                if reached_start {
                    break;
                }
            }
        }

        let mut open = core.timelines.lock().await;
        // Closed, or closed and opened again, in the meantime.
        let Some(current) = open.get_mut(&key).filter(|open| Arc::ptr_eq(&open.timeline, &old)) else { continue };
        // Nothing more from the old one once the new one's items are out.
        current.task.abort();
        let _ = (&mut current.task).await;
        let values = items.iter().map(|i| convert_timeline_item(i, &own_user)).collect();
        emit(host, Event::Timeline(TimelineUpdate { room_id: key.clone(), diffs: vec![Diff::Reset { values }] }));
        *current = OpenTimeline { timeline, task: follow(host, core, &key, stream)? };
    }
    Ok(())
}

/// Pass on what changes in a timeline to the UI.
fn follow(
    host: &Host,
    core: &Arc<MatrixCore>,
    key: &str,
    stream: impl Stream<Item = Vec<VectorDiff<Arc<TimelineItem>>>> + Send + 'static,
) -> Result<JoinHandle<()>> {
    let (host, core, key, own_user) = (host.clone(), core.clone(), key.to_owned(), core.own_user_id()?);
    Ok(tokio::spawn(async move {
        pin_mut!(stream);
        while let Some(diffs) = stream.next().await {
            if core.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let converted: Vec<_> = diffs.into_iter().map(|d| convert_diff(d, &own_user)).collect();

            emit(&host, Event::Timeline(TimelineUpdate { room_id: key.clone(), diffs: converted }));
        }
    }))
}

/// Try the files the server refused once more, so that they say again they
/// weren't sent. The SDK only says so as it happens: in a timeline opened
/// since, they look like they're still on their way.
async fn retry_refused_files(core: &MatrixCore, room_id: &RoomId) -> matrix_sdk::Result<()> {
    let store = core.client.state_store();
    for request in store.load_send_queue_requests(room_id).await? {
        if request.is_wedged() && matches!(request.kind, QueuedRequestKind::MediaUpload { .. }) {
            store.update_send_queue_request_status(room_id, &request.transaction_id, None).await?;
            if let Some(room) = core.client.get_room(room_id) {
                room.send_queue().set_enabled(true);
            }
        }
    }
    Ok(())
}

/// Mark everything up to the newest event as read, in the room or in the
/// thread that's open in its place.
pub async fn mark_as_read(core: &MatrixCore, room_id: &RoomId, thread_root: Option<&str>) -> Result<()> {
    use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;

    let timeline = get(core, room_id, thread_root).await?;
    // A server that doesn't count threads apart may take a receipt in one for
    // the whole room. With threading support on, this only counts messages
    // outside threads: nobody reading a thread has seen those.
    if thread_root.is_some() && timeline.room().num_unread_messages() > 0 {
        return Ok(());
    }
    let sent = timeline.mark_as_read(ReceiptType::Read).await?;
    // The room's timeline leaves thread replies out, so its receipt stops short
    // of a newer one, which would keep the room unread for good.
    if thread_root.is_none() && !sent && timeline.room().unread_notification_counts().notification_count > 0 {
        super::rooms::mark_read(core, room_id).await?;
    }
    Ok(())
}

/// Send a read receipt for one specific event.
pub async fn send_read_receipt(
    core: &MatrixCore,
    room_id: &RoomId,
    event_id: &str,
) -> Result<()> {
    use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;

    let timeline = get(core, room_id, None).await?;
    let event_id: OwnedEventId = EventId::parse(event_id)?;
    timeline.send_single_receipt(ReceiptType::Read, event_id).await?;
    Ok(())
}

/// Build a Matrix `Thumbnail` from a `VideoThumbnail` when available.
fn to_matrix_thumbnail(thumb: super::media::VideoThumbnail) -> Option<matrix_sdk::attachment::Thumbnail> {
    use matrix_sdk::ruma::UInt;
    let content_type = thumb.mime.parse::<mime::Mime>().ok()?;
    let size = UInt::try_from(thumb.bytes.len()).ok()?;
    Some(matrix_sdk::attachment::Thumbnail {
        data: thumb.bytes,
        content_type,
        height: UInt::from(thumb.height),
        width: UInt::from(thumb.width),
        size,
    })
}

/// Upload and send a file. `body` becomes the filename shown in the timeline.
pub async fn send_attachment(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    path: &str,
    caption: Option<String>,
) -> Result<()> {
    use matrix_sdk_ui::timeline::{AttachmentConfig, AttachmentSource};

    let timeline = for_sending(core, room_id, thread_root).await?;
    let path = std::path::PathBuf::from(path);

    // Given the path, the SDK would upload the file as it is, a photo's
    // location included. Read before the preview is made, so a file that's
    // gone says so at once.
    let bytes = strip_location(tokio::fs::read(&path).await?)?;

    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let thumbnail = if mime.type_() == mime::VIDEO {
        let thumb_path = path.clone();
        tokio::task::spawn_blocking(move || super::media::extract_video_thumbnail(&thumb_path))
            .await
            .ok()
            .flatten()
            .and_then(to_matrix_thumbnail)
    } else {
        None
    };
    let config = AttachmentConfig {
        caption: caption.map(TextMessageEventContent::plain),
        thumbnail,
        ..Default::default()
    };

    let filename = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    timeline
        .send_attachment(AttachmentSource::Data { bytes, filename }, mime, config)
        .use_send_queue()
        .await
        .map_err(|e| Error::Other(format!("upload failed: {e}")))?;
    Ok(())
}

/// Send bytes we already hold as a file — a pasted screenshot, a dropped image
/// the WebView handed us as data rather than as a path.
///
/// The filename comes from the WebView and is only ever a *label*: it names the
/// attachment in the timeline and picks the mime type when the caller didn't
/// supply one. It's reduced to a single path component all the same, so a name
/// like `../../x` can't be interpreted as a path by anything downstream.
pub async fn send_attachment_data(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    filename: &str,
    mime: Option<&str>,
    bytes: Vec<u8>,
    caption: Option<String>,
) -> Result<()> {
    use matrix_sdk_ui::timeline::{AttachmentConfig, AttachmentSource};

    if bytes.is_empty() {
        return Err(Error::Other("there was nothing in that file".into()));
    }

    let bytes = strip_location(bytes)?;
    let filename = safe_filename(filename);
    // Trust the caller's mime when it parses — the clipboard knows what it's
    // holding better than a guess from an invented filename does.
    let mime = mime
        .and_then(|m| m.parse::<mime::Mime>().ok())
        .unwrap_or_else(|| mime_guess::from_path(&filename).first_or_octet_stream());

    let timeline = for_sending(core, room_id, thread_root).await?;
    let thumbnail = if mime.type_() == mime::VIDEO {
        let ext = std::path::Path::new(&filename).extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_owned();
        let data = bytes.clone();
        tokio::task::spawn_blocking(move || super::media::extract_video_thumbnail_bytes(&data, &ext))
            .await
            .ok()
            .flatten()
            .and_then(to_matrix_thumbnail)
    } else {
        None
    };
    let config = AttachmentConfig {
        caption: caption.map(TextMessageEventContent::plain),
        thumbnail,
        ..Default::default()
    };

    timeline
        .send_attachment(AttachmentSource::Data { bytes, filename }, mime, config)
        .use_send_queue()
        .await
        .map_err(|e| Error::Other(format!("upload failed: {e}")))?;
    Ok(())
}

/// Send a recorded voice message (an Ogg/Opus file): marked as voice
/// (MSC3245) with its length and waveform (MSC3246, values 0 to 1), so
/// clients draw it as a voice message rather than an audio file.
pub async fn send_voice(
    core: &MatrixCore,
    room_id: &RoomId,
    thread_root: Option<&str>,
    bytes: Vec<u8>,
    duration: std::time::Duration,
    waveform: Vec<f32>,
) -> Result<()> {
    use matrix_sdk::attachment::{AttachmentInfo, BaseAudioInfo};
    use matrix_sdk_ui::timeline::{AttachmentConfig, AttachmentSource};

    if bytes.is_empty() {
        return Err(Error::Other("the recording was empty".into()));
    }
    let size = matrix_sdk::ruma::UInt::new(bytes.len() as u64);
    let info = BaseAudioInfo {
        duration: Some(duration),
        size,
        waveform: Some(waveform.into_iter().map(|w| w.clamp(0., 1.)).collect()),
    };
    let config = AttachmentConfig { info: Some(AttachmentInfo::Voice(info)), ..Default::default() };
    let filename = format!("voice-message-{}.ogg", chrono_stamp());
    let mime: mime::Mime = "audio/ogg".parse().map_err(|e| Error::Other(format!("{e}")))?;

    let timeline = for_sending(core, room_id, thread_root).await?;
    timeline
        .send_attachment(AttachmentSource::Data { bytes, filename }, mime, config)
        .use_send_queue()
        .await
        .map_err(|e| Error::Other(format!("upload failed: {e}")))?;
    Ok(())
}

/// Seconds since the epoch, to tell one recording's file name from the next.
fn chrono_stamp() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// Reduce a caller-supplied name to something safe to use as a filename.
fn safe_filename(filename: &str) -> String {
    let trimmed = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| c == '.' || c.is_whitespace() || c.is_control());

    if trimmed.is_empty() { "attachment".to_owned() } else { trimmed.to_owned() }
}

#[cfg(test)]
mod emote_tests {
    use super::{EmoteRef, substitute_emotes};

    fn blobcat() -> Vec<EmoteRef> {
        vec![
            EmoteRef { shortcode: "blobcat".into(), url: "mxc://veil.gg/cat".into() },
            EmoteRef { shortcode: "uwu".into(), url: "mxc://veil.gg/uwu".into() },
        ]
    }

    #[test]
    fn replaces_a_shortcode_with_an_emoticon_image() {
        let html = substitute_emotes("hello :blobcat:", &blobcat()).expect("a replacement");
        assert!(html.starts_with("hello <img data-mx-emoticon "));
        assert!(html.contains("src=\"mxc://veil.gg/cat\""));
        // The shortcode stays as alt text, so clients without the pack still
        // read `:blobcat:` rather than nothing.
        assert!(html.contains("alt=\":blobcat:\""));
    }

    #[test]
    fn leaves_text_with_no_emotes_alone() {
        assert!(substitute_emotes("nothing here", &blobcat()).is_none());
        // A shortcode we don't have is somebody else's, or a typo. Either way
        // it stays as written.
        assert!(substitute_emotes("what about :nope:", &blobcat()).is_none());
    }

    #[test]
    fn keeps_the_markdown_it_was_given() {
        let html =
            substitute_emotes("<strong>yes</strong> :uwu:", &blobcat()).expect("a replacement");
        assert!(html.starts_with("<strong>yes</strong> <img "));
    }

    #[test]
    fn never_writes_into_a_tag() {
        // An autolinked URL that happens to contain a shortcode must not have
        // an <img> spliced into the middle of its href.
        let source = "<a href=\"https://x.example/:blobcat:\">link</a> and :blobcat:";
        let html = substitute_emotes(source, &blobcat()).expect("a replacement");

        assert!(html.contains("href=\"https://x.example/:blobcat:\""));
        assert_eq!(html.matches("<img").count(), 1);
    }

    #[test]
    fn replaces_every_occurrence() {
        let html = substitute_emotes(":uwu: :uwu: :blobcat:", &blobcat()).expect("replacements");
        assert_eq!(html.matches("<img").count(), 3);
    }

    #[test]
    fn survives_text_that_isnt_ascii() {
        let html = substitute_emotes("labas 👋 :uwu: ačiū", &blobcat()).expect("a replacement");
        assert!(html.starts_with("labas 👋 <img"));
        assert!(html.ends_with(" ačiū"));
    }

    #[test]
    fn ignores_an_emote_whose_url_isnt_on_a_homeserver() {
        let remote = vec![EmoteRef {
            shortcode: "tracker".into(),
            url: "https://evil.example/pixel.gif".into(),
        }];
        assert!(substitute_emotes("hi :tracker:", &remote).is_none());
    }

    #[test]
    fn a_lone_colon_is_just_a_colon() {
        assert!(substitute_emotes("ratio 3:1, right", &blobcat()).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::safe_filename;

    mod mentions {
        use matrix_sdk::ruma::events::room::message::MessageType;

        use super::super::{build_message, find_word, link_name};
        use crate::dto::{MentionRef, SendOptions};

        fn options(body: &str, mentions: &[(&str, &str)]) -> SendOptions {
            SendOptions {
                body: body.into(),
                markdown: true,
                reply_to: None,
                thread_root: None,
                msgtype: None,
                emotes: vec![],
                mentions: mentions.iter().map(|(id, name)| MentionRef { user_id: (*id).into(), name: (*name).into() }).collect(),
                role_mentions: vec![],
            }
        }

        #[test]
        fn names_become_pills_and_mentions() {
            let content = build_message(&options("hi Bob, see *this*", &[("@bob:x.org", "Bob"), ("@gone:x.org", "Gone")]));
            let MessageType::Text(text) = &content.msgtype else { panic!() };
            let html = &text.formatted.as_ref().unwrap().body;
            assert!(html.contains("<a href=\"https://matrix.to/#/@bob:x.org\">Bob</a>"), "{html}");
            assert!(html.contains("<em>this</em>"), "{html}");
            let ids: Vec<String> = content.mentions.unwrap().user_ids.iter().map(ToString::to_string).collect();
            // Someone whose name was deleted from the text isn't notified.
            assert_eq!(ids, vec!["@bob:x.org".to_owned()]);
        }

        #[test]
        fn plain_text_without_mentions_stays_plain() {
            let content = build_message(&options("hello", &[]));
            let MessageType::Text(text) = &content.msgtype else { panic!() };
            assert!(text.formatted.is_none());
            assert!(content.mentions.is_none());
        }

        #[test]
        fn only_whole_words_outside_tags_and_links() {
            assert_eq!(find_word("Also Al", "Al", 0), Some(5));
            assert_eq!(find_word("Alan", "Al", 0), None);
            let html = link_name("Al <img alt=\"Al\"> <a href=\"x\">Al</a>", "Al", "@al:x");
            assert_eq!(html, "<a href=\"https://matrix.to/#/@al:x\">Al</a> <img alt=\"Al\"> <a href=\"x\">Al</a>");
        }

        #[test]
        fn role_mentions_expand_members_into_m_mentions() {
            let mut opts = options("hey @Gamers ready?", &[]);
            opts.role_mentions = vec![
                crate::dto::RoleMentionRef {
                    name: "@Gamers".into(),
                    user_ids: vec!["@alice:x.org".into(), "@bob:x.org".into()],
                },
                crate::dto::RoleMentionRef {
                    name: "@Unused".into(),
                    user_ids: vec!["@carol:x.org".into()],
                },
            ];
            let content = build_message(&opts);
            let ids: Vec<String> = content.mentions.unwrap().user_ids.iter().map(ToString::to_string).collect();
            assert_eq!(ids, vec!["@alice:x.org".to_owned(), "@bob:x.org".to_owned()]);
        }
    }

    #[test]
    fn keeps_an_ordinary_name() {
        assert_eq!(safe_filename("screenshot.png"), "screenshot.png");
        assert_eq!(safe_filename("ekrano nuotrauka.png"), "ekrano nuotrauka.png");
    }

    #[test]
    fn reduces_a_path_to_its_last_component() {
        assert_eq!(safe_filename("../../etc/passwd"), "passwd");
        assert_eq!(safe_filename("C:\\windows\\system32\\x.dll"), "x.dll");
    }

    #[test]
    fn never_returns_something_unusable() {
        // A name that is only separators, dots or blank has nothing left after
        // trimming, and an empty filename is not a valid attachment.
        assert_eq!(safe_filename("../.."), "attachment");
        assert_eq!(safe_filename("   "), "attachment");
        assert_eq!(safe_filename(""), "attachment");
    }
}

/// The set of events currently pinned in a room, newest pinned first.
pub async fn pinned_events(core: &MatrixCore, room_id: &RoomId) -> Result<Vec<TimelineItemDto>> {
    use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent};

    let room = core.room(&room_id.to_owned())?;
    let own_user = core.own_user_id()?;

    let ids = match room.load_pinned_events().await {
        Ok(Some(ids)) => ids,
        Ok(None) => room.pinned_event_ids().unwrap_or_default(),
        Err(_) => room.pinned_event_ids().unwrap_or_default(),
    };
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let live = get(core, room_id, None).await.ok();
    let mut out = Vec::with_capacity(ids.len());

    for event_id in ids.into_iter().rev() {
        if let Some(tl) = live.as_ref()
            && let Some(item) = tl.item_by_event_id(&event_id).await
        {
            let ev = crate::dto::convert_event_item(&item, &own_user);
            out.push(TimelineItemDto {
                id: event_id.to_string(),
                kind: crate::dto::TimelineRowKind::Event,
                timestamp: Some(ev.timestamp),
                event: Some(Box::new(ev)),
            });
            continue;
        }

        let Ok(fetched) = room.event(&event_id, None).await else {
            continue;
        };
        let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncMessageLikeEvent::Original(ev),
        ))) = fetched.raw().deserialize()
        else {
            continue;
        };

        let member = room.get_member_no_sync(&ev.sender).await.ok().flatten();
        let sender_name = member.as_ref().and_then(|m| m.display_name().map(str::to_owned));
        let sender_avatar = member.as_ref().and_then(|m| m.avatar_url().map(|u| u.to_string()));
        let timestamp: u64 = ev.origin_server_ts.get().into();
        let content = crate::dto::convert_message_type(&ev.content.msgtype);

        out.push(TimelineItemDto {
            id: event_id.to_string(),
            kind: crate::dto::TimelineRowKind::Event,
            timestamp: Some(timestamp),
            event: Some(Box::new(crate::dto::EventItemDto {
                event_id: Some(event_id.to_string()),
                transaction_id: None,
                sender: ev.sender.to_string(),
                sender_name,
                sender_avatar,
                timestamp,
                is_own: ev.sender == own_user,
                is_editable: false,
                can_reply: true,
                is_highlighted: false,
                is_edited: false,
                is_emoji_only: false,
                send_state: None,
                shield: None,
                content,
                reactions: Vec::new(),
                reply: None,
                thread_root: None,
                thread_summary: None,
                read_receipts: Vec::new(),
            })),
        });
    }

    Ok(out)
}

/// Pin or unpin an event in a room (`m.room.pinned_events`).
pub async fn pin_event(core: &MatrixCore, room_id: &RoomId, event_id: &str, pin: bool) -> Result<bool> {
    let room = core.room(&room_id.to_owned())?;
    let event_id = EventId::parse(event_id)?;
    let changed = if pin {
        room.pin_event(&event_id).await?
    } else {
        room.unpin_event(&event_id).await?
    };
    Ok(changed)
}

/// The plain-text body of an event, for building reply previews in the composer.
pub async fn event_body(
    core: &MatrixCore,
    room_id: &RoomId,
    event_id: &str,
) -> Result<Option<String>> {
    let timeline = get(core, room_id, None).await?;
    let event_id = EventId::parse(event_id)?;

    let Some(item) = timeline.item_by_event_id(&event_id).await else {
        return Ok(None);
    };

    use matrix_sdk_ui::timeline::{MsgLikeKind, TimelineItemContent};
    let body = match item.content() {
        TimelineItemContent::MsgLike(msg) => match &msg.kind {
            MsgLikeKind::Message(m) => Some(match m.msgtype() {
                MessageType::Text(t) => t.body.clone(),
                other => other.body().to_owned(),
            }),
            _ => None,
        },
        _ => None,
    };
    Ok(body)
}
