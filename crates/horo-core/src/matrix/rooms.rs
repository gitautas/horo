//! Room summaries and the stream that keeps the sidebar current.

use std::{sync::Arc, time::Duration};

use futures_util::{StreamExt, pin_mut};
use matrix_sdk::{
    Room, RoomMemberships, RoomState,
    ruma::{
        OwnedRoomId, RoomId,
        events::room::{member::MembershipState, power_levels::UserPowerLevel},
    },
};
use matrix_sdk_base::RoomInfoNotableUpdateReasons;
use matrix_sdk_ui::room_list_service::filters;
use tokio::task::JoinHandle;

use crate::{
    dto::{
        Diff, LatestEvent, NotifyMode, RoomMemberDto, RoomMembership, RoomSummary, RoomsUpdate, SpaceSummary,
        Verification,
    },
    error::{Error, Result},
    events::{Event, Host},
    matrix::MatrixCore,
    media_metadata::strip_location,
};

/// How many rooms the sliding-sync window holds at once. Large enough that a
/// normal account is fully loaded on first paint, small enough to stay cheap.
const ROOM_PAGE_SIZE: usize = 300;

/// Spell out the membership rather than `Debug`-formatting it: the frontend
/// branches on these strings, so they're an API, not a debugging aid.
fn membership_state_str(state: &MembershipState) -> &'static str {
    match state {
        MembershipState::Join => "join",
        MembershipState::Invite => "invite",
        MembershipState::Leave => "leave",
        MembershipState::Ban => "ban",
        MembershipState::Knock => "knock",
        _ => "unknown",
    }
}

/// The room types that mean "a call you join", not "a room you read".
///
/// There is no agreed value. MSC3417 proposed `org.matrix.msc3417.call`,
/// Element shipped `m.video_room` and, before that, `io.element.video`, and a
/// room made by any of them is a room the user expects to see. Ruma only models
/// the MSC3417 spelling, and only behind a feature we don't enable, so the
/// comparison is on the raw string.
const CALL_ROOM_TYPES: &[&str] = &["m.video_room", "io.element.video", "org.matrix.msc3417.call"];

/// Whether a room is a call rather than a conversation.
pub fn is_call_room_type(room_type: Option<&str>) -> bool {
    room_type.is_some_and(|t| CALL_ROOM_TYPES.contains(&t))
}

/// Whether a room exists to hold data rather than to be visited.
///
/// This used to be "any room type we don't recognise", which is what MSC1772
/// suggests — and it made voice rooms vanish from the sidebar while every other
/// client still listed them under their space. A room the user joined
/// disappearing is a much worse failure than an odd room appearing, so the test
/// is now an explicit list of the types we know are storage.
///
/// Spaces aren't listed: they're drawn in their own rail and carry `is_space`.
fn is_utility_room_type(room_type: Option<&str>) -> bool {
    room_type == Some(crate::matrix::packs::PACK_ROOM_TYPE)
}

fn room_type_str(room: &Room) -> Option<String> {
    room.room_type().map(|t| t.as_str().to_owned())
}

pub fn membership(state: RoomState) -> RoomMembership {
    match state {
        RoomState::Joined => RoomMembership::Joined,
        RoomState::Left => RoomMembership::Left,
        RoomState::Invited => RoomMembership::Invited,
        RoomState::Knocked => RoomMembership::Knocked,
        RoomState::Banned => RoomMembership::Banned,
    }
}

/// Pull a preview line out of a room's latest event.
///
/// We read the raw JSON rather than matching every event type: the sidebar only
/// needs one line of text, and a preview is never worth failing a room summary
/// over.
async fn latest_event(room: &Room) -> Option<LatestEvent> {
    use matrix_sdk_base::latest_event::LatestEventValue;

    let value = room.latest_event();
    let joined = joined_at(&value).is_some();
    if let Some((sender, timestamp)) = newer_encrypted(room, &value, joined).await {
        let sender_name = sender_name(room, &sender).await;
        return Some(LatestEvent { sender, sender_name, body: "encrypted message".to_owned(), timestamp });
    }
    if joined {
        return None;
    }
    let timestamp = value.timestamp().map(|t| t.0.into()).unwrap_or(0);

    let (sender, body) = match &value {
        LatestEventValue::Remote(event) => {
            let json: serde_json::Value = event.raw().deserialize_as_unchecked().ok()?;
            let sender = json.get("sender")?.as_str()?.to_owned();
            let body = preview_from_content(&json)?;
            (sender, body)
        }
        LatestEventValue::LocalIsSending(local)
        | LatestEventValue::LocalCannotBeSent(local)
        | LatestEventValue::LocalHasBeenSent { value: local, .. } => {
            let content = local.content.deserialize().ok()?;
            let json = serde_json::to_value(&content).ok()?;
            let body = preview_from_content(&serde_json::json!({ "content": json }))
                .unwrap_or_else(|| "…".to_owned());
            (room.own_user_id().to_string(), body)
        }
        LatestEventValue::RemoteInvite { inviter, .. } => (
            inviter.as_ref().map(|u| u.to_string()).unwrap_or_default(),
            "invited you".to_owned(),
        ),
        LatestEventValue::None => return None,
    };

    let sender_name = sender_name(room, &sender).await;
    Some(LatestEvent { sender, sender_name, body, timestamp })
}

async fn sender_name(room: &Room, sender: &str) -> Option<String> {
    let user_id = matrix_sdk::ruma::UserId::parse(sender).ok()?;
    let member = room.get_member_no_sync(&user_id).await.ok().flatten()?;
    member.display_name().map(str::to_owned)
}

/// When the SDK's latest event is somebody's membership, its time.
///
/// It settles for your own join (or a knock you could answer) when it finds
/// no message. That's nothing anybody said, so it's no preview; it still says
/// when the room was last touched, for the list's order.
fn joined_at(value: &matrix_sdk_base::latest_event::LatestEventValue) -> Option<u64> {
    let matrix_sdk_base::latest_event::LatestEventValue::Remote(event) = value else { return None };
    let kind = event.raw().get_field::<String>("type").ok().flatten()?;
    (kind == "m.room.member").then(|| event.timestamp().map_or(0, |t| t.0.into()))
}

/// Who sent the room's newest message and when, if it's one this device
/// can't decrypt.
///
/// The SDK never calls such a message the latest, so a room this device has
/// no keys for would be previewed by whatever older thing it could read.
/// Once the key turns up, the cache holds the decrypted message instead and
/// the SDK picks it itself.
async fn newer_encrypted(
    room: &Room,
    value: &matrix_sdk_base::latest_event::LatestEventValue,
    joined: bool,
) -> Option<(String, u64)> {
    use matrix_sdk_base::latest_event::LatestEventValue;

    // A message on its way out is newer than anything in the cache.
    if matches!(value, LatestEventValue::LocalIsSending(_) | LatestEventValue::LocalCannotBeSent(_))
        || room.state() != RoomState::Joined
        || !room.encryption_state().is_encrypted()
    {
        return None;
    }
    // A membership isn't worth stopping at: an older message says more.
    let known = value.event_id().filter(|_| !joined);
    let (cache, _handles) = room.event_cache().await.ok()?;
    cache
        .rfind_map_event_in_memory_by(|event| {
            if known.is_some() && event.event_id() == known {
                return Some(None);
            }
            let json: serde_json::Value = event.raw().deserialize_as_unchecked().ok()?;
            encrypted_message(&json).map(Some)
        })
        .await
        .ok()
        .flatten()
        .flatten()
}

/// The sender and time of an event that is still encrypted, unless it was
/// deleted, or is an edit of or a reaction to another message (which of
/// those it is travels outside the encryption).
fn encrypted_message(json: &serde_json::Value) -> Option<(String, u64)> {
    if json.get("type")?.as_str()? != "m.room.encrypted" {
        return None;
    }
    let content = json.get("content")?;
    // What deleting leaves has no algorithm.
    content.get("algorithm")?;
    let relation = content.get("m.relates_to").and_then(|r| r.get("rel_type")).and_then(|r| r.as_str());
    if matches!(relation, Some("m.replace" | "m.annotation")) {
        return None;
    }
    Some((json.get("sender")?.as_str()?.to_owned(), json.get("origin_server_ts")?.as_u64()?))
}

fn preview_from_content(json: &serde_json::Value) -> Option<String> {
    let content = json.get("content")?;
    let body = content
        .get("m.new_content")
        .and_then(|c| c.get("body"))
        .or_else(|| content.get("body"))
        .and_then(|b| b.as_str());
    if let Some(body) = body {
        let is_reply = content
            .get("m.relates_to")
            .and_then(|r| r.get("m.in_reply_to"))
            .is_some();
        let body = if is_reply { strip_reply_fallback(body) } else { body };
        return Some(body.chars().take(140).collect());
    }
    match json.get("type").and_then(|t| t.as_str()) {
        Some("m.room.encrypted") => Some("encrypted message".to_owned()),
        // The SDK counts a call's ring as the room's latest event, and its
        // type is no sentence; nor is the timeline showing it any more.
        Some(
            "m.rtc.notification"
            | "org.matrix.msc4075.rtc.notification"
            | "m.call.notify"
            | "org.matrix.msc4075.call.notify"
            | "m.call.invite",
        ) => Some("started a call".to_owned()),
        Some("m.sticker") => Some("sticker".to_owned()),
        Some(other) => Some(other.to_owned()),
        None => None,
    }
}

/// Drop the Matrix plain-text reply fallback (`> <@user:server> …\n\n`) from a
/// reply's `body`, returning the reply text itself.
///
/// Clients that emit the legacy fallback put the quoted message at the top of
/// `body` as `>`-prefixed lines followed by a blank line; without stripping it,
/// a one-line preview shows the quoted Matrix user ID instead of the reply.
pub(super) fn strip_reply_fallback(body: &str) -> &str {
    let mut rest = body;
    let mut stripped = false;
    while let Some(after_gt) = rest.strip_prefix('>') {
        let is_quote_line = after_gt.is_empty()
            || after_gt.starts_with(' ')
            || after_gt.starts_with('\n')
            || after_gt.starts_with('\r');
        if !is_quote_line {
            break;
        }
        stripped = true;
        match rest.find('\n') {
            Some(nl) => rest = &rest[nl + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    if !stripped {
        return body;
    }
    if let Some(after_blank) = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n')) {
        rest = after_blank;
    }
    if rest.trim().is_empty() { body } else { rest }
}

pub async fn summarise(room: &Room) -> Result<RoomSummary> {
    let counts = room.unread_notification_counts();
    let notification_count = counts.notification_count;
    let highlight_count = counts.highlight_count;
    let is_marked_unread = room.is_marked_unread();

    // `is_direct` hits the store, and a store hiccup shouldn't sink the whole
    // summary — a room that's wrongly grouped is better than a missing room.
    let is_direct = room.is_direct().await.unwrap_or(false);
    let dm_partner = is_direct.then(|| crate::matrix::presence::dm_partner(room)).flatten();

    // A DM is named after the person in it. The SDK's cached name is
    // computed from the room's heroes, and a store that synced before it
    // knew them keeps calling the room "2 people" long after it does.
    let partner_name = match &dm_partner {
        Some(user) => room.get_member_no_sync(user).await.ok().flatten().and_then(|m| m.display_name().map(str::to_owned)),
        None => None,
    };
    let name = match (partner_name, room.cached_display_name()) {
        (Some(name), _) if room.name().is_none() => name,
        (_, Some(name)) => name.to_string(),
        (_, None) => room
            .display_name()
            .await
            .map(|n| n.to_string())
            .unwrap_or_else(|_| room.room_id().to_string()),
    };

    let notify_mode = room.cached_user_defined_notification_mode().map(NotifyMode::from);
    let muted = notify_mode == Some(NotifyMode::Mute);

    let parent_spaces = collect_parent_spaces(room).await;
    let room_type = room_type_str(room);
    let room_type = room_type.as_deref();
    let participants = call_participants(room);

    Ok(RoomSummary {
        id: room.room_id().to_string(),
        name,
        topic: room.topic(),
        canonical_alias: room.canonical_alias().map(|a| a.to_string()),
        avatar_url: room.avatar_url().map(|u| u.to_string()),
        is_direct,
        dm_user_id: dm_partner.map(|u| u.to_string()),
        is_encrypted: room.encryption_state().is_encrypted(),
        is_space: room.is_space(),
        is_utility: is_utility_room_type(room_type),
        is_muted: muted,
        notify_mode,
        membership: membership(room.state()),
        notification_count,
        highlight_count,
        has_unread: notification_count > 0 || highlight_count > 0 || is_marked_unread,
        is_marked_unread,
        member_count: room.joined_members_count(),
        latest: latest_event(room).await,
        // Not every server's stamp is a time, so a room you've joined but
        // nobody has spoken in goes by when you joined.
        recency: room.recency_stamp().map_or(0, u64::from).max(joined_at(&room.latest_event()).unwrap_or(0)),
        parent_spaces,
        has_active_call: room.has_active_room_call(),
        call_media: call_media(room, &participants).await,
        call_participants: participants,
        is_video_room: room.is_call() || is_call_room_type(room_type),
    })
}

/// Everyone in the room's call, in the order they joined. The SDK lists one
/// entry per membership, so someone on their phone and laptop appears twice.
fn call_participants(room: &Room) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for user in room.active_room_call_participants() {
        let user = user.to_string();
        if !out.contains(&user) {
            out.push(user);
        }
    }
    out
}

/// Read `im.horo.camera` and `im.horo.screen` from active
/// `org.matrix.msc3401.call.member` state events in this room.
async fn call_media(room: &Room, active_users: &[String]) -> std::collections::HashMap<String, crate::dto::CallMediaState> {
    let mut out = std::collections::HashMap::new();
    if active_users.is_empty() {
        return out;
    }
    let ev_type = matrix_sdk::ruma::events::StateEventType::from("org.matrix.msc3401.call.member");
    let Ok(events) = room.get_state_events(ev_type).await else {
        return out;
    };
    for raw in events {
        let json = match &raw {
            matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Sync(r) => {
                r.deserialize_as_unchecked::<serde_json::Value>()
            }
            matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Stripped(r) => {
                r.deserialize_as_unchecked::<serde_json::Value>()
            }
        };
        let Ok(json) = json else {
            continue;
        };
        let Some(sender) = json.get("sender").and_then(|v| v.as_str()) else {
            continue;
        };
        if !active_users.iter().any(|u| u == sender) {
            continue;
        }
        let Some(content) = json.get("content").and_then(|v| v.as_object()) else {
            continue;
        };
        if content.get("application").is_none() && content.get("memberships").is_none() {
            continue;
        }
        let camera = content.get("im.horo.camera").and_then(|v| v.as_bool()).unwrap_or(false);
        let screen = content.get("im.horo.screen").and_then(|v| v.as_bool()).unwrap_or(false);
        if camera || screen {
            let entry = out.entry(sender.to_owned()).or_insert_with(crate::dto::CallMediaState::default);
            entry.camera |= camera;
            entry.screen |= screen;
        }
    }
    out
}

async fn collect_parent_spaces(room: &Room) -> Vec<String> {
    use matrix_sdk::room::ParentSpace;

    let Ok(stream) = room.parent_spaces().await else {
        return Vec::new();
    };
    pin_mut!(stream);

    let mut out = Vec::new();
    while let Some(Ok(parent)) = stream.next().await {
        let id = match parent {
            ParentSpace::Reciprocal(space) | ParentSpace::WithPowerlevel(space) => {
                space.room_id().to_owned()
            }
            ParentSpace::Illegitimate(space) => space.room_id().to_owned(),
            ParentSpace::Unverifiable(room_id) => room_id,
        };
        out.push(id.to_string());
    }
    out
}

/// Stream room-list changes to the frontend as diffs.
///
/// The sliding-sync list yields `VectorDiff`s; we translate each one and pass it
/// through so the UI mutates its list in place. A full `Reset` arrives first,
/// and again whenever the filter changes.
pub fn spawn_room_list_task(host: Host, core: Arc<MatrixCore>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let all_rooms = match core.room_list.all_rooms().await {
            Ok(rooms) => rooms,
            Err(e) => {
                tracing::error!("couldn't open the room list: {e}");
                return;
            }
        };

        let (stream, controller) = all_rooms.entries_with_dynamic_adapters(ROOM_PAGE_SIZE);
        // Nothing is emitted until a filter is set. "Everything we haven't left"
        // is the list the sidebar wants; joined/invited splitting happens in the UI.
        controller.set_filter(Box::new(filters::new_filter_non_left()));

        pin_mut!(stream);
        let mut updates = core.client.room_info_notable_update_receiver();

        loop {
            let diffs = tokio::select! {
                diffs = stream.next() => match diffs {
                    Some(diffs) => diffs,
                    None => break,
                },
                // The list skips an update that only moves a room up, and with
                // it a count that went down, as after a reply of your own.
                // Looked at here, in turn with the list's own diffs, so an
                // older summary can't come after this one.
                update = updates.recv() => {
                    if let Ok(update) = update
                        && update.reasons == RoomInfoNotableUpdateReasons::RECENCY_STAMP
                        && count_dropped(&core, &update.room_id).await
                    {
                        emit_room_refresh(&host, &core, &update.room_id).await;
                    }
                    continue;
                }
            };
            if core.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }

            let mut converted = Vec::with_capacity(diffs.len());
            for diff in diffs {
                converted.push(convert_room_diff(diff).await);
            }

            // Fold into the mirror and take a sequence number in one locked
            // step, so the snapshot a `get_rooms` returns always states exactly
            // which batches it already contains.
            let update = {
                let mut mirror = core.rooms.lock().await;
                for diff in &converted {
                    apply_diff(&mut mirror.rooms, diff);
                }
                mirror.seq += 1;
                RoomsUpdate { seq: mirror.seq, diffs: converted }
            };

            crate::events::emit(&host, Event::Rooms(update));
        }
    })
}

/// Whether less is unread in a room than the UI was last told. A count that
/// went up has to wait for the list: the banner it raises quotes the room's
/// latest message, and that isn't known yet.
async fn count_dropped(core: &MatrixCore, room_id: &RoomId) -> bool {
    let Some(room) = core.client.get_room(room_id) else { return false };
    let now = room.unread_notification_counts();
    let mirror = core.rooms.lock().await;
    mirror.rooms.iter().any(|told| told.id == room_id.as_str() && now.notification_count < told.notification_count)
}

/// How often call rosters are checked for memberships that ran out.
const CALL_EXPIRY_CHECK: Duration = Duration::from_secs(15);

/// Drop people from call rosters once their membership expires.
///
/// The room list only re-summarises a room when its state changes, and a
/// membership running out isn't a change: a client that crashed or slept
/// through its hang-up never sends one. Its owner stayed in the sidebar's
/// roster until something else happened in that room, which in a quiet voice
/// room could be days. The SDK already discounts expired memberships when
/// asked, so this asks again every so often and pushes any room whose answer
/// moved on from what the UI was last told.
pub fn spawn_call_expiry_task(host: Host, core: Arc<MatrixCore>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(CALL_EXPIRY_CHECK);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            if core.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let stale: Vec<OwnedRoomId> = {
                let mirror = core.rooms.lock().await;
                mirror
                    .rooms
                    .iter()
                    .filter(|summary| !summary.call_participants.is_empty() || summary.has_active_call)
                    .filter_map(|summary| {
                        let room = core.client.get_room(<&RoomId>::try_from(summary.id.as_str()).ok()?)?;
                        let now_in = call_participants(&room);
                        if now_in == summary.call_participants && room.has_active_room_call() == summary.has_active_call {
                            return None;
                        }
                        let gone: Vec<&String> = summary.call_participants.iter().filter(|u| !now_in.contains(u)).collect();
                        tracing::info!("call roster in {} ran out for {gone:?}", summary.name);
                        Some(room.room_id().to_owned())
                    })
                    .collect()
            };
            for room_id in stale {
                emit_room_refresh(&host, &core, &room_id).await;
            }
        }
    })
}

/// Refresh a room's preview when a message this device can't decrypt arrives.
///
/// The room list re-summarises a room when the SDK's idea of its latest event
/// changes, and such a message never changes that ([`newer_encrypted`]).
pub fn spawn_encrypted_preview_task(host: Host, core: Arc<MatrixCore>) -> JoinHandle<()> {
    use tokio::sync::broadcast::error::RecvError;

    tokio::spawn(async move {
        let mut updates = core.client.event_cache().subscribe_to_room_generic_updates();
        loop {
            let room_id = match updates.recv().await {
                Ok(update) => update.room_id,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            };
            if core.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let Some(room) = core.client.get_room(&room_id) else { continue };
            if !room.encryption_state().is_encrypted() {
                continue;
            }
            let latest = latest_event(&room).await;
            let stale = {
                let mirror = core.rooms.lock().await;
                mirror.rooms.iter().any(|r| r.id == room_id.as_str() && r.latest != latest)
            };
            if stale {
                emit_room_refresh(&host, &core, &room_id).await;
            }
        }
    })
}

/// Push a fresh summary of one room, as if the room list had reported it.
///
/// The sidebar's stream only emits a diff when the SDK marks a room's info
/// notable, and notification settings aren't room state — they're global push
/// rules — so nothing about muting reaches the UI on its own.
///
/// Folding into the mirror under the same lock the stream uses keeps `seq`
/// meaning what it claims to: batch N is the Nth change to the list.
pub async fn emit_room_refresh(host: &Host, core: &MatrixCore, room_id: &RoomId) {
    let Ok(room) = core.room(&room_id.to_owned()) else { return };
    let value = summarise_or_placeholder(&room).await;

    let update = {
        let mut mirror = core.rooms.lock().await;
        // A room the UI doesn't list has nothing to update: emitting a `Set`
        // for an index we made up would shuffle somebody else's row.
        let Some(index) = mirror.rooms.iter().position(|r| r.id == value.id) else {
            return;
        };
        mirror.rooms[index] = value.clone();
        mirror.seq += 1;
        RoomsUpdate { seq: mirror.seq, diffs: vec![Diff::Set { index, value }] }
    };

    crate::events::emit(host, Event::Rooms(update));
}

/// Replay a diff onto the mirror. Index-bearing operations are bounds-checked:
/// a malformed diff should leave the mirror stale, never panic the sync task.
fn apply_diff(list: &mut Vec<RoomSummary>, diff: &Diff<RoomSummary>) {
    match diff {
        Diff::Append { values } => list.extend(values.iter().cloned()),
        Diff::Clear => list.clear(),
        Diff::PushFront { value } => list.insert(0, value.clone()),
        Diff::PushBack { value } => list.push(value.clone()),
        Diff::PopFront => {
            if !list.is_empty() {
                list.remove(0);
            }
        }
        Diff::PopBack => {
            list.pop();
        }
        Diff::Insert { index, value } if *index <= list.len() => {
            list.insert(*index, value.clone())
        }
        Diff::Set { index, value } if *index < list.len() => list[*index] = value.clone(),
        Diff::Remove { index } if *index < list.len() => {
            list.remove(*index);
        }
        Diff::Truncate { length } => list.truncate(*length),
        Diff::Reset { values } => *list = values.clone(),
        other => tracing::warn!("out-of-range room diff ignored: {other:?}"),
    }
}

async fn summarise_or_placeholder(room: &Room) -> RoomSummary {
    match summarise(room).await {
        Ok(summary) => summary,
        Err(e) => {
            tracing::warn!("couldn't summarise {}: {e}", room.room_id());
            RoomSummary {
                id: room.room_id().to_string(),
                name: room.room_id().to_string(),
                topic: None,
                canonical_alias: None,
                avatar_url: None,
                is_direct: false,
                dm_user_id: None,
                is_encrypted: false,
                is_space: false,
                is_utility: false,
                is_muted: false,
                notify_mode: None,
                membership: membership(room.state()),
                notification_count: 0,
                highlight_count: 0,
                has_unread: false,
                is_marked_unread: false,
                member_count: 0,
                latest: None,
                recency: 0,
                parent_spaces: Vec::new(),
                has_active_call: false,
                call_participants: Vec::new(),
                call_media: std::collections::HashMap::new(),
                is_video_room: false,
            }
        }
    }
}

async fn summarise_all(rooms: Vec<impl std::ops::Deref<Target = Room>>) -> Vec<RoomSummary> {
    let mut out = Vec::with_capacity(rooms.len());
    for room in rooms {
        out.push(summarise_or_placeholder(&room).await);
    }
    out
}

async fn convert_room_diff(
    diff: matrix_sdk_ui::eyeball_im::VectorDiff<matrix_sdk_ui::room_list_service::RoomListItem>,
) -> Diff<RoomSummary> {
    use matrix_sdk_ui::eyeball_im::VectorDiff;

    match diff {
        VectorDiff::Append { values } => {
            Diff::Append { values: summarise_all(values.into_iter().collect()).await }
        }
        VectorDiff::Clear => Diff::Clear,
        VectorDiff::PushFront { value } => {
            Diff::PushFront { value: summarise_or_placeholder(&value).await }
        }
        VectorDiff::PushBack { value } => {
            Diff::PushBack { value: summarise_or_placeholder(&value).await }
        }
        VectorDiff::PopFront => Diff::PopFront,
        VectorDiff::PopBack => Diff::PopBack,
        VectorDiff::Insert { index, value } => {
            Diff::Insert { index, value: summarise_or_placeholder(&value).await }
        }
        VectorDiff::Set { index, value } => {
            Diff::Set { index, value: summarise_or_placeholder(&value).await }
        }
        VectorDiff::Remove { index } => Diff::Remove { index },
        VectorDiff::Truncate { length } => Diff::Truncate { length },
        VectorDiff::Reset { values } => {
            Diff::Reset { values: summarise_all(values.into_iter().collect()).await }
        }
    }
}

// ---------------------------------------------------------------------------
// one-shot queries
// ---------------------------------------------------------------------------

pub async fn members(core: &MatrixCore, room_id: &RoomId) -> Result<Vec<RoomMemberDto>> {
    let room = core
        .client
        .get_room(room_id)
        .ok_or_else(|| Error::UnknownRoom(room_id.to_string()))?;

    // The member list is lazily loaded; make sure we have it before reading.
    if !room.are_members_synced() {
        room.sync_members().await?;
    }

    let members = room.members(RoomMemberships::ACTIVE).await?;
    let encryption = core.client.encryption();

    let mut out = Vec::with_capacity(members.len());
    for member in members {
        // Cross-signing state is per-user and needs a store read, so a failure
        // degrades to "unknown" rather than dropping the member.
        let verification = match encryption.get_user_identity(member.user_id()).await {
            Ok(Some(identity)) if identity.is_verified() => Verification::Verified,
            Ok(Some(_)) => Verification::Unverified,
            _ => Verification::Unknown,
        };

        out.push(RoomMemberDto {
            user_id: member.user_id().to_string(),
            display_name: member.display_name().map(str::to_owned),
            avatar_url: member.avatar_url().map(|u| u.to_string()),
            // Room creators have "infinite" power from room version 12; clamp
            // so the value stays sortable alongside ordinary integer levels.
            power_level: match member.power_level() {
                UserPowerLevel::Infinite => i64::MAX,
                UserPowerLevel::Int(v) => v.into(),
                // `UserPowerLevel` is non-exhaustive; treat anything new as an
                // ordinary member rather than guessing at its authority.
                _ => 0,
            },
            membership: membership_state_str(member.membership()).to_owned(),
            is_ignored: member.is_ignored(),
            verification,
        });
    }

    // Power level descending, then name — the ordering the design's member list uses.
    out.sort_by(|a, b| {
        b.power_level
            .cmp(&a.power_level)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    Ok(out)
}

/// Spaces the user is in, with the rooms each one contains.
pub async fn spaces(core: &MatrixCore) -> Result<Vec<SpaceSummary>> {
    let mut out = Vec::new();

    for room in core.client.joined_rooms() {
        if !room.is_space() {
            continue;
        }

        let children = space_children(&room).await;
        let counts = room.unread_notification_counts();

        out.push(SpaceSummary {
            id: room.room_id().to_string(),
            name: room
                .cached_display_name()
                .map(|n| n.to_string())
                .unwrap_or_else(|| room.room_id().to_string()),
            avatar_url: room.avatar_url().map(|u| u.to_string()),
            children,
            notification_count: counts.notification_count,
            highlight_count: counts.highlight_count,
        });
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

async fn space_children(space: &Room) -> Vec<String> {
    use matrix_sdk::ruma::events::space::child::SpaceChildEventContent;

    let Ok(events) = space.get_state_events_static::<SpaceChildEventContent>().await else {
        return Vec::new();
    };

    let mut children: Vec<ChildOrder> = events
        .into_iter()
        .filter_map(|raw| {
            let event = raw.deserialize().ok()?;
            let state_key = event.state_key().to_owned();

            // Spec says a child whose content is empty has been removed from the
            // space. We only check that the event still has content rather than
            // insisting on a non-empty `via`: not every server round-trips that
            // field, and dropping a real child leaves the space looking empty —
            // a much worse failure than keeping a stale one.
            let original = event.as_sync()?.as_original()?;
            Some(ChildOrder {
                order: original.content.order.as_ref().map(|o| o.as_str().to_owned()),
                ts: original.origin_server_ts.0.into(),
                id: state_key.to_string(),
            })
        })
        .collect();

    // The sidebar lists a space's rooms in this order, so it has to be the one
    // every client agrees on rather than whatever order the store kept them in.
    children.sort_by(ChildOrder::cmp);
    children.into_iter().map(|c| c.id).collect()
}

/// Where a room sits in its space, by the spec's rule: an explicit `order`
/// first, compared as strings; then when it was added; then the room ID, so
/// two clients never disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChildOrder {
    order: Option<String>,
    ts: u64,
    id: String,
}

impl ChildOrder {
    fn cmp(a: &Self, b: &Self) -> std::cmp::Ordering {
        // Rooms with an order come before rooms without one.
        let by_order = match (&a.order, &b.order) {
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        by_order.then(a.ts.cmp(&b.ts)).then_with(|| a.id.cmp(&b.id))
    }
}

// ---------------------------------------------------------------------------
// room actions
// ---------------------------------------------------------------------------

/// What the create-room dialog collects.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewRoom {
    pub name: String,
    #[serde(default)]
    pub topic: Option<String>,
    /// Anyone can find and join it, and it gets listed in the directory.
    #[serde(default)]
    pub is_public: bool,
    /// Alias localpart for a public room — `movies`, not `#movies:server`.
    #[serde(default)]
    pub alias: Option<String>,
    /// The alias was made up from the name, not typed: if it's taken, take
    /// the first free `alias-2`, `alias-3`… rather than failing.
    #[serde(default)]
    pub alias_flexible: bool,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default)]
    pub invite: Vec<String>,
    /// The space to file it under, if one was open when the user hit create.
    #[serde(default)]
    pub parent_space: Option<String>,
    /// The parent space's category (`im.horo.categories`) to file it under.
    #[serde(default)]
    pub category: Option<String>,
    /// A voice room: a call you join by opening it, with chat alongside.
    #[serde(default)]
    pub voice: bool,
    /// A Matrix space (`m.space`) for grouping rooms and voice channels.
    #[serde(default)]
    pub is_space: bool,
}

/// The room type a new voice room gets. Of the spellings in
/// [`CALL_ROOM_TYPES`] it's the one Element Call's rooms use and the one Ruma
/// knows as `RoomType::Call`, so Element and the SDK both see a call room.
const VOICE_ROOM_TYPE: &str = "org.matrix.msc3417.call";

/// Power levels for a room we create, so that everyone in it can join a call.
///
/// Joining is writing a call membership state event, and state defaults to
/// moderators only, which leaves a call nobody else can join. The override
/// replaces the default `events` map wholesale, so it restates Synapse's
/// defaults rather than losing them — the same thing Element does.
fn power_levels_for_calls() -> serde_json::Value {
    serde_json::json!({
        "events": {
            "m.room.name": 50,
            "m.room.power_levels": 100,
            "m.room.history_visibility": 100,
            "m.room.canonical_alias": 50,
            "m.room.avatar": 50,
            "m.room.tombstone": 100,
            "m.room.server_acl": 100,
            "m.room.encryption": 100,
            "org.matrix.msc3401.call.member": 0,
        },
    })
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewRoomResult {
    pub room_id: String,
    /// The room exists, but it couldn't be filed under the space. Not an error:
    /// the room is real and usable, it's just loose.
    pub space_warning: Option<String>,
}

/// Create a room, and file it under a space if one was open.
pub async fn create(core: &MatrixCore, new: NewRoom) -> Result<NewRoomResult> {
    use matrix_sdk::ruma::{
        api::client::room::{Visibility, create_room},
        events::{InitialStateEvent, room::encryption::RoomEncryptionEventContent},
        serde::Raw,
    };

    let name = new.name.trim();
    if name.is_empty() {
        return Err(Error::Other("give it a name first~".into()));
    }

    let mut request = create_room::v3::Request::new();
    request.name = Some(name.to_owned());
    request.topic = new.topic.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());

    request.preset = Some(if new.is_public {
        create_room::v3::RoomPreset::PublicChat
    } else {
        create_room::v3::RoomPreset::PrivateChat
    });
    // Directory listing follows the join rule: a room nobody may join has no
    // business being advertised.
    request.visibility = if new.is_public { Visibility::Public } else { Visibility::Private };

    // An alias is a nickname for the room, not a permission: an invite-only
    // room can have one, and having one doesn't let anybody in. Who can join is
    // the join rule, set by the preset above.
    //
    // The user types `movies`; tolerate them typing `#movies:server` too.
    request.room_alias_name = new
        .alias
        .map(|a| a.trim().trim_start_matches('#').split(':').next().unwrap_or("").to_owned())
        .filter(|a| !a.is_empty());
    if new.alias_flexible
        && let Some(base) = request.room_alias_name.take()
    {
        request.room_alias_name = Some(free_alias(core, &base).await);
    }

    for user in &new.invite {
        request.invite.push(matrix_sdk::ruma::UserId::parse(user)?);
    }

    // Encryption can only ever be turned on here. There is no supported way to
    // encrypt a room after the fact, and no way at all to undo it. Spaces don't
    // hold encrypted messages.
    if new.encrypted && !new.is_space {
        request.initial_state.push(
            InitialStateEvent::with_empty_state_key(
                RoomEncryptionEventContent::with_recommended_defaults(),
            )
            .to_raw_any(),
        );
    }

    // A private room made inside a space is the space's, the way a Discord
    // channel belongs to its server: anyone in the space can walk in, and
    // nobody else can. Invite-only would leave everyone the space lets in
    // looking at a list of rooms they can't open.
    if !new.is_public && !new.is_space
        && let Some(space_id) = &new.parent_space
    {
        request.initial_state.push(
            InitialStateEvent::with_empty_state_key(space_members_only(RoomId::parse(
                space_id,
            )?))
            .to_raw_any(),
        );
    }

    // Every room, not just voice rooms: a text room has a call button too.
    if !new.is_space {
        request.power_level_content_override = Some(
            Raw::new(&power_levels_for_calls())
                .map(Raw::cast_unchecked)
                .map_err(|e| Error::Other(e.to_string()))?,
        );
    }

    if new.is_space {
        request.creation_content = Some(
            Raw::new(&serde_json::json!({ "type": "m.space" }))
                .map(Raw::cast_unchecked)
                .map_err(|e| Error::Other(e.to_string()))?,
        );
    } else if new.voice {
        request.creation_content = Some(
            Raw::new(&serde_json::json!({ "type": VOICE_ROOM_TYPE }))
                .map(Raw::cast_unchecked)
                .map_err(|e| Error::Other(e.to_string()))?,
        );
    }

    let room = core.client.create_room(request).await?;
    let room_id = room.room_id().to_owned();

    let space_warning = match new.parent_space {
        Some(space_id) => match add_to_space(core, &space_id, &room_id).await {
            Err(e) => Some(format!("made the room, but couldn't add it to that space — {e}")),
            Ok(()) => match new.category {
                Some(category) => {
                    let edit = super::categories::Edit::Assign { room: room_id.to_string(), category: Some(category) };
                    match super::categories::edit(core, &RoomId::parse(&space_id)?, edit).await {
                        Ok(_) => None,
                        Err(e) => Some(format!("made the room, but couldn't put it in that category — {e}")),
                    }
                }
                None => None,
            },
        },
        None => None,
    };

    Ok(NewRoomResult { room_id: room_id.to_string(), space_warning })
}

/// `base`, or the first of `base-2`, `base-3`… nobody holds on our server.
/// When the server can't say, `base`: the create then fails as it would have.
async fn free_alias(core: &MatrixCore, base: &str) -> String {
    use matrix_sdk::ruma::{OwnedRoomAliasId, api::error::ErrorKind};

    let Ok(own) = core.own_user_id() else { return base.to_owned() };
    for candidate in alias_candidates(base).take(20) {
        let Ok(alias) = OwnedRoomAliasId::try_from(format!("#{candidate}:{}", own.server_name())) else { return base.to_owned() };
        match core.client.resolve_room_alias(&alias).await {
            Ok(_) => continue,
            Err(e) if matches!(e.client_api_error_kind(), Some(ErrorKind::NotFound)) => return candidate,
            Err(_) => return base.to_owned(),
        }
    }
    base.to_owned()
}

/// `movies`, `movies-2`, `movies-3`, …
fn alias_candidates(base: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once(base.to_owned()).chain((2..).map(move |n| format!("{base}-{n}")))
}

/// Join rules that let in whoever is in `space`, and nobody else uninvited.
fn space_members_only(
    space: matrix_sdk::ruma::OwnedRoomId,
) -> matrix_sdk::ruma::events::room::join_rules::RoomJoinRulesEventContent {
    use matrix_sdk::ruma::events::room::join_rules::{AllowRule, RoomJoinRulesEventContent};
    RoomJoinRulesEventContent::restricted(vec![AllowRule::room_membership(space)])
}

/// How joining a space and its rooms went.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinSpaceResult {
    /// Rooms joined along with the space.
    pub joined: u32,
    /// Rooms in it we couldn't get into: invite-only ones, and failures.
    pub left_out: u32,
}

/// Join a space and every room in it we're allowed into — joining a Discord
/// server, rather than joining a folder and then each room by hand.
///
/// Rooms are best-effort: the space is the thing asked for, and a room that
/// won't have us is counted rather than undoing the rest. Rooms joined
/// later can still be joined from the sidebar, which lists the ones we're
/// not in.
pub async fn join_space(
    core: &MatrixCore,
    space_id: &RoomId,
    via: &[String],
) -> Result<JoinSpaceResult> {
    join(core, space_id.as_str(), via).await?;

    let children = super::directory::space_rooms(core, space_id).await?;
    let mut result = JoinSpaceResult { joined: 0, left_out: 0 };

    for child in children {
        if child.is_space {
            continue;
        }
        let already = RoomId::parse(&child.id)
            .ok()
            .and_then(|id| core.client.get_room(&id))
            .is_some_and(|room| room.state() == RoomState::Joined);
        if already {
            continue;
        }
        // Only these can be walked into; asking for the rest just fails.
        if child.join_rule != "public" && child.join_rule != "restricted" {
            result.left_out += 1;
            continue;
        }
        // Their `via` first, then the space's: a child with none is usually on
        // the same server as the space.
        let child_via = if child.via.is_empty() { via } else { &child.via };
        match join(core, &child.id, child_via).await {
            Ok(_) => result.joined += 1,
            Err(e) => {
                tracing::warn!("joined {space_id} but not its room {}: {e}", child.id);
                result.left_out += 1;
            }
        }
    }

    Ok(result)
}

/// How opening a space's rooms to its members went.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenedRooms {
    /// Invite-only rooms that space members can now join.
    pub opened: u32,
    /// Invite-only rooms we don't have the power to change.
    pub not_allowed: u32,
}

/// Let everyone in a space into its invite-only rooms.
///
/// For spaces whose rooms were made before rooms followed their space: those
/// are invite-only, so someone new to the space sees nothing they can open.
/// Public rooms are already open, and rooms with other rules were set that
/// way on purpose, so only invite-only ones change.
pub async fn open_space_rooms(core: &MatrixCore, space_id: &RoomId) -> Result<OpenedRooms> {
    use matrix_sdk::ruma::{events::StateEventType, room::JoinRule};

    let space = core.room(&space_id.to_owned())?;
    let us = core.own_user_id()?;
    let mut result = OpenedRooms { opened: 0, not_allowed: 0 };

    for child in space_children(&space).await {
        let Some(room) = RoomId::parse(&child).ok().and_then(|id| core.client.get_room(&id))
        else {
            continue;
        };
        if room.state() != RoomState::Joined || room.is_space() {
            continue;
        }
        if !matches!(room.join_rule(), Some(JoinRule::Invite)) {
            continue;
        }

        let levels = room.power_levels_or_default().await;
        if !levels.user_can_send_state(&us, StateEventType::RoomJoinRules) {
            result.not_allowed += 1;
            continue;
        }
        match room.send_state_event(space_members_only(space_id.to_owned())).await {
            Ok(_) => result.opened += 1,
            Err(e) => {
                tracing::warn!("couldn't open {child} to {space_id}: {e}");
                result.not_allowed += 1;
            }
        }
    }

    Ok(result)
}

/// Record a room as a child of a space, from both ends.
///
/// Membership of a space is written twice and neither half is reliable alone —
/// the trap in ARCHITECTURE.md. The space's `m.space.child` is the half other
/// clients read, but it's a state event in the *space*, which is frequently
/// someone else's; the room's own `m.space.parent` is one we can always write,
/// because we just created the room and hold every power in it.
///
/// Writing both is also what makes a new room appear under its space *now*: the
/// room summary carries `parent_spaces`, which arrives with the room's own
/// diff, while the space's children list is only re-read on a slow poll.
///
/// Best-effort by design. A room that exists but isn't filed is a far better
/// outcome than a failed creation.
async fn add_to_space(core: &MatrixCore, space_id: &str, child: &RoomId) -> Result<()> {
    use matrix_sdk::ruma::events::space::{
        child::SpaceChildEventContent, parent::SpaceParentEventContent,
    };

    let space_id = RoomId::parse(space_id)?;
    let space = core
        .client
        .get_room(&space_id)
        .ok_or_else(|| Error::UnknownRoom(space_id.to_string()))?;

    // `via` is where someone should try to join; the server that just created
    // the room is the only one that certainly has it.
    let server = core.own_user_id()?.server_name().to_owned();

    // The child's side first: it always succeeds, so the room is where the user
    // expects it even when the space rejects us.
    if let Some(room) = core.client.get_room(child) {
        let mut parent = SpaceParentEventContent::new(vec![server.clone()]);
        parent.canonical = true;
        if let Err(e) = room.send_state_event_for_key(&space_id, parent).await {
            tracing::warn!("couldn't record the space as this room's parent: {e}");
        }
    }

    space.send_state_event_for_key(child, SpaceChildEventContent::new(vec![server])).await?;

    Ok(())
}

/// Rename a room and/or change its topic. `None` leaves a field alone.
pub async fn update(
    core: &MatrixCore,
    room_id: &RoomId,
    name: Option<String>,
    topic: Option<String>,
) -> Result<()> {
    let room = core.room(&room_id.to_owned())?;

    if let Some(name) = name {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(Error::Other("a room needs a name~".into()));
        }
        room.set_name(name).await?;
    }

    // An empty topic is a real value: it's how you clear one.
    if let Some(topic) = topic {
        room.set_room_topic(topic.trim()).await?;
    }

    Ok(())
}

/// Upload a new room avatar (`m.room.avatar`).
pub async fn upload_avatar(core: &MatrixCore, room_id: &RoomId, bytes: Vec<u8>, mime_str: &str) -> Result<()> {
    let room = core.room(&room_id.to_owned())?;
    let mime: mime::Mime = mime_str.parse().map_err(|_| Error::Other("unsupported image format".into()))?;
    room.upload_avatar(&mime, strip_location(bytes)?, None).await?;
    Ok(())
}

/// Remove the room's avatar (`m.room.avatar`).
pub async fn remove_avatar(core: &MatrixCore, room_id: &RoomId) -> Result<()> {
    let room = core.room(&room_id.to_owned())?;
    room.remove_avatar().await?;
    Ok(())
}

/// What this account is allowed to change about a room.
///
/// Read once when the room panel opens rather than carried on every summary:
/// it needs the power-level state event, and the answer only matters for the
/// room you're looking at.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomPermissions {
    pub can_rename: bool,
    pub can_set_topic: bool,
    pub can_set_avatar: bool,
    pub can_invite: bool,
    /// Whether "delete" can work: it needs the power to lock the room and to
    /// remove every other member, which means outranking all of them.
    pub can_delete: bool,
}

pub async fn permissions(core: &MatrixCore, room_id: &RoomId) -> Result<RoomPermissions> {
    use matrix_sdk::ruma::events::StateEventType;

    let room = core.room(&room_id.to_owned())?;
    let user_id = core.own_user_id()?;

    // `_or_default` rather than a hard error: a room whose power levels we
    // can't read yet should let the user try and let the server be the
    // authority, not refuse on a guess.
    let levels = room.power_levels_or_default().await;

    let others = others_in(&room, &user_id).await;
    let can_delete = levels.user_can_send_state(&user_id, StateEventType::RoomJoinRules)
        && others.iter().all(|other| levels.user_can_kick_user(&user_id, other));

    Ok(RoomPermissions {
        can_rename: levels.user_can_send_state(&user_id, StateEventType::RoomName),
        can_set_topic: levels.user_can_send_state(&user_id, StateEventType::RoomTopic),
        can_set_avatar: levels.user_can_send_state(&user_id, StateEventType::RoomAvatar),
        can_invite: levels.user_can_invite(&user_id),
        can_delete,
    })
}

/// Everyone in the room or on their way in, but us.
async fn others_in(room: &Room, us: &matrix_sdk::ruma::UserId) -> Vec<matrix_sdk::ruma::OwnedUserId> {
    use matrix_sdk::RoomMemberships;

    room.members(RoomMemberships::JOIN | RoomMemberships::INVITE | RoomMemberships::KNOCK)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.user_id().to_owned())
        .filter(|id| id != us)
        .collect()
}

/// Delete a room, as far as Matrix allows.
///
/// There is no delete in Matrix: a room exists as long as any server holds
/// it. What Discord's "delete channel" means to the people in it is that the
/// room is gone from their list and nobody can get back in, and that we can
/// do: take it out of its spaces, lock it to invite only, remove everyone,
/// then leave and forget it. Its history stays on the servers that have it.
///
/// The lock comes before the removals so nobody can walk back in while we're
/// still working through the list, and the removals before our leave because
/// once we're out we have no power left to use.
pub async fn delete(core: &MatrixCore, room_id: &RoomId) -> Result<()> {
    use std::collections::HashSet;

    use matrix_sdk::ruma::{
        OwnedRoomAliasId,
        api::client::{
            alias::delete_alias,
            directory::set_room_visibility,
            room::{Visibility, aliases as room_aliases},
        },
        events::room::{
            canonical_alias::RoomCanonicalAliasEventContent,
            join_rules::{JoinRule, RoomJoinRulesEventContent},
        },
    };

    let room = core.room(&room_id.to_owned())?;
    let us = core.own_user_id()?;

    let allowed = permissions(core, room_id).await?.can_delete;
    if !allowed {
        return Err(Error::Other(
            "you can't delete this one — someone here has as much power as you".into(),
        ));
    }

    // Best-effort: a space we can't edit still lists the room, but the room
    // is just as unreachable once it's locked and empty.
    for space_id in collect_parent_spaces(&room).await {
        if let Err(e) = unlist_from_space(core, &space_id, room_id).await {
            tracing::warn!("couldn't take {room_id} out of {space_id}: {e}");
        }
    }

    // Unpublish from the server's public room directory so it doesn't linger
    // after deletion.
    if let Err(e) = core
        .client
        .send(set_room_visibility::v3::Request::new(room_id.to_owned(), Visibility::Private))
        .await
    {
        tracing::warn!("couldn't unpublish {room_id} from directory: {e}");
    }

    // Release all room aliases (canonical, alt, and any local aliases registered
    // on the homeserver) so the address can be reused for a new room.
    let mut aliases_to_delete: HashSet<OwnedRoomAliasId> = HashSet::new();
    let had_canonical_state = room.canonical_alias().is_some() || !room.alt_aliases().is_empty();
    if let Some(canonical) = room.canonical_alias() {
        aliases_to_delete.insert(canonical);
    }
    for alt in room.alt_aliases() {
        aliases_to_delete.insert(alt);
    }
    if let Ok(resp) = core.client.send(room_aliases::v3::Request::new(room_id.to_owned())).await {
        for alias in resp.aliases {
            aliases_to_delete.insert(alias);
        }
    }
    if had_canonical_state
        && let Err(e) = room.send_state_event(RoomCanonicalAliasEventContent::new()).await
    {
        tracing::warn!("couldn't clear canonical alias state on {room_id}: {e}");
    }
    for alias in aliases_to_delete {
        if let Err(e) = core.client.send(delete_alias::v3::Request::new(alias.clone())).await {
            tracing::warn!("couldn't delete alias {alias} for {room_id}: {e}");
        }
    }

    room.send_state_event(RoomJoinRulesEventContent::new(JoinRule::Invite)).await?;

    for user in others_in(&room, &us).await {
        if let Err(e) = room.kick_user(&user, Some("the room was deleted")).await {
            tracing::warn!("couldn't remove {user} from {room_id}: {e}");
        }
    }

    super::timeline::close_all(core, room_id).await;
    room.leave().await?;
    // Forgetting is tidying up: the room has already gone from the sidebar.
    if let Some(room) = core.client.get_room(room_id)
        && let Err(e) = room.forget().await
    {
        tracing::warn!("left {room_id} but couldn't forget it: {e}");
    }
    Ok(())
}

/// Delete a room alias from the user's homeserver directory (e.g. to release an
/// address left behind by a previously deleted room).
///
/// Accepts either a bare localpart (`general`) or a full alias (`#general:server`).
pub async fn delete_alias(core: &MatrixCore, alias_or_localpart: &str) -> Result<()> {
    use matrix_sdk::ruma::{OwnedRoomAliasId, api::client::alias::delete_alias};

    let clean = alias_or_localpart.trim().trim_start_matches('#');
    if clean.is_empty() {
        return Err(Error::Other("no address to release".into()));
    }
    let full = if clean.contains(':') {
        format!("#{clean}")
    } else {
        format!("#{clean}:{}", core.own_user_id()?.server_name())
    };
    let alias = OwnedRoomAliasId::try_from(full.as_str())
        .map_err(|e| Error::Other(format!("invalid room alias '{full}': {e}")))?;
    core.client.send(delete_alias::v3::Request::new(alias)).await?;
    Ok(())
}

/// Take a room out of a space. Content `{}` is how the spec says "removed";
/// an empty `via` alone reads as a child to clients that don't check it.
async fn unlist_from_space(core: &MatrixCore, space_id: &str, child: &RoomId) -> Result<()> {
    let space_id = RoomId::parse(space_id)?;
    let space = core
        .client
        .get_room(&space_id)
        .ok_or_else(|| Error::UnknownRoom(space_id.to_string()))?;
    space
        .send_state_event_raw("m.space.child", child.as_str(), serde_json::json!({}))
        .await?;
    Ok(())
}

/// How long a join may take before we give up on hearing back.
///
/// Joining a room on another homeserver is the slowest call in the API: ours
/// has to fetch the room's whole state over federation before it answers, and
/// for a big room on matrix.org that's routinely minutes. The SDK's default of
/// 30 seconds turned those joins into an "error sending request" while the
/// server carried on and joined anyway.
const JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Join by alias or ID.
///
/// Parse any Matrix room/space address or invite URL into `(room_id_or_alias, via_servers)`.
///
/// Accepts:
/// - Raw room IDs or aliases: `!id:server`, `!v12roomid`, `#alias:server`
/// - `horo://join/<id_or_alias>[?via=server]`
/// - `matrix:r/<alias>` or `matrix:roomid/<id>[?via=server]`
/// - `https://matrix.to/#/<id_or_alias>[?via=server]`
/// - Custom web/homeserver links like `https://m.uwu.lt/#/!id` (automatically
///   adds the host as a `via` server for v12 room IDs without `:domain`).
pub fn parse_join_target(raw: &str) -> Option<(String, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut via = Vec::new();
    let mut push_via = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !via.iter().any(|v: &String| v == s) {
            via.push(s.to_owned());
        }
    };

    let decode = |s: &str| -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };

    let extract_query_via = |query: &str, push: &mut dyn FnMut(&str)| {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "via"
            {
                let decoded = decode(v);
                push(&decoded);
            }
        }
    };

    // Direct room ID or alias.
    if trimmed.starts_with('!') || trimmed.starts_with('#') {
        let (target, query) = trimmed.split_once('?').unwrap_or((trimmed, ""));
        extract_query_via(query, &mut push_via);
        return Some((decode(target), via));
    }

    // `horo://join/<target>[?via=...]`
    if let Some(rest) = trimmed.strip_prefix("horo://").or_else(|| trimmed.strip_prefix("HORO://")) {
        let rest = rest.trim_start_matches('/');
        let rest = rest.strip_prefix("join/").unwrap_or(rest);
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        extract_query_via(query, &mut push_via);
        let target = decode(path.trim_matches('/'));
        if target.starts_with('!') || target.starts_with('#') {
            return Some((target, via));
        }
        return None;
    }

    // `matrix:r/<alias>` or `matrix:roomid/<id>` (MSC2312)
    if let Some(rest) = trimmed.strip_prefix("matrix:").or_else(|| trimmed.strip_prefix("MATRIX:")) {
        let rest = rest.trim_start_matches('/');
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        extract_query_via(query, &mut push_via);
        if let Some(alias) = path.strip_prefix("r/") {
            let alias = decode(alias.split('/').next().unwrap_or(""));
            if !alias.is_empty() {
                return Some((if alias.starts_with('#') { alias } else { format!("#{alias}") }, via));
            }
        } else if let Some(id) = path.strip_prefix("roomid/") {
            let id = decode(id.split('/').next().unwrap_or(""));
            if !id.is_empty() {
                return Some((if id.starts_with('!') { id } else { format!("!{id}") }, via));
            }
        }
        return None;
    }

    // `https://<host>/#/<target>[?via=...]` (matrix.to, Element, custom homeserver link)
    if let Ok(url) = url::Url::parse(trimmed) {
        let host = url.host_str().map(str::to_owned);
        if let Some(q) = url.query() {
            extract_query_via(q, &mut push_via);
        }
        let candidate = url
            .fragment()
            .map(|f| f.trim_start_matches('/'))
            .filter(|f| !f.is_empty())
            .or_else(|| {
                let p = url.path().trim_start_matches('/');
                (!p.is_empty()).then_some(p)
            })?;
        let (path, query) = candidate.split_once('?').unwrap_or((candidate, ""));
        extract_query_via(query, &mut push_via);
        // Strip leading `room/` if an Element-style `/#/room/!id` URL was pasted.
        let path = path.strip_prefix("room/").unwrap_or(path);
        let seg = path.split('/').next().unwrap_or("");
        let mut target = decode(seg);
        // Custom join links like `https://uwu.lt/join/#uwu:m.uwu.lt` lose the
        // leading `#` because URL parsing treats `#` as the fragment delimiter.
        if !target.starts_with('!')
            && !target.starts_with('#')
            && url.path().trim_end_matches('/').ends_with("/join")
            && url.fragment().is_some_and(|f| !f.starts_with('/'))
            && target.contains(':')
        {
            target = format!("#{target}");
        }
        if target.starts_with('!') || target.starts_with('#') {
            // For v12 room IDs (no `:domain`), use the link's host as a `via`
            // fallback unless it's the generic `matrix.to` redirector.
            drop(push_via);
            if target.starts_with('!')
                && !target.contains(':')
                && via.is_empty()
                && let Some(h) = host
                && h != "matrix.to"
                && !h.trim().is_empty()
            {
                via.push(h);
            }
            return Some((target, via));
        }
    }

    None
}

/// Extract the first Matrix / horo room or space invite URL from a message
/// body (`horo://join/...`, `matrix:r/...`, `matrix:roomid/...`,
/// `https://matrix.to/#/...`, or a custom homeserver `/#/` or `/join/` link).
pub fn first_invite_link(body: &str) -> Option<String> {
    for token in body.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\''));
        let lower_prefix = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
        let has_scheme = lower_prefix.starts_with("horo://")
            || lower_prefix.starts_with("matrix:")
            || lower_prefix.starts_with("https://")
            || lower_prefix.starts_with("http://");
        if !has_scheme {
            continue;
        }
        let cleaned = trimmed.trim_end_matches(['.', ',', ';', '!', '?']);
        if parse_join_target(cleaned).is_some() {
            return Some(cleaned.to_owned());
        }
    }
    None
}

/// `via` matters for a room ID on another homeserver: ours has never heard of
/// it and needs to be told whom to ask. An alias carries its own answer, which
/// the server resolves during the join.
pub async fn join(core: &MatrixCore, alias_or_id: &str, via: &[String]) -> Result<String> {
    use matrix_sdk::{config::RequestConfig, ruma::api::client::membership::join_room_by_id_or_alias};

    let (parsed_target, mut merged_via) = match parse_join_target(alias_or_id) {
        Some((t, v)) => (t, v),
        None => (alias_or_id.trim().to_owned(), Vec::new()),
    };
    for s in via {
        if !merged_via.iter().any(|v| v == s) {
            merged_via.push(s.clone());
        }
    }

    let target = matrix_sdk::ruma::RoomOrAliasId::parse(parsed_target.as_str())?;
    let servers = super::directory::parse_via(&merged_via);

    // The slow part, sent by hand so it can have a long timeout of its own
    // rather than raising it for every request. No retries: the server keeps
    // working on a join we stopped waiting for, and a retry just queues up
    // behind it.
    let mut request = join_room_by_id_or_alias::v3::Request::new(target);
    request.via = servers;
    let response = core
        .client
        .send(request)
        .with_request_config(RequestConfig::new().timeout(JOIN_TIMEOUT).disable_retry())
        .await?;

    // Then the SDK's own join, which is instant now that we're in, and does the
    // local bookkeeping the raw request skips — marking the room joined so it
    // can be opened before the next sync says so.
    let room = core.client.join_room_by_id_or_alias((&*response.room_id).into(), &[]).await?;
    Ok(room.room_id().to_string())
}

/// Leave a room. Deliberately *not* forget — see PLAN.md.
///
/// Matrix has no delete, and the two halves behave very differently. Leaving
/// tells the server you're out: the room turns `Left`, the sidebar filters it
/// away, and nothing local is deleted. Forgetting additionally drops the room
/// from the local store, which is where all four of the faults recorded in
/// PLAN.md came from — including one that can't be fixed from this side, where
/// a sync already in flight writes the room back and `restore_session` loads it
/// again at startup. So this leaves, and stops.
///
/// The open timeline goes first. It subscribes to the room's event cache, and a
/// stream still pulling on a room the server has stopped sending us is at best
/// pointless — the same subscription is what turned forgetting into a panic.
///
/// One exception is not ours to make: `Room::leave` forgets the room *for us*
/// when it was in the `Invited` state, because that's what declining an invite
/// means to the SDK. An invite has no local history to lose, so it doesn't grow
/// the ghost that PLAN.md describes, but it does mean "we never call forget" is
/// true of this function and not of the invite path underneath it.
///
/// Calling this on a room already left is a no-op, not an error: `leave_impl`
/// skips any room whose state is `Left` or `Banned` and reports success.
pub async fn leave(core: &MatrixCore, room_id: &RoomId) -> Result<()> {
    let room = core.room(&room_id.to_owned())?;
    tracing::debug!("leaving {room_id} (state {:?})", room.state());

    super::timeline::close_all(core, room_id).await;
    room.leave().await?;
    Ok(())
}

pub async fn set_typing(core: &MatrixCore, room_id: &RoomId, typing: bool) -> Result<()> {
    core.room(&room_id.to_owned())?.typing_notice(typing).await?;
    Ok(())
}

pub async fn set_marked_unread(core: &MatrixCore, room_id: &RoomId, unread: bool) -> Result<()> {
    core.room(&room_id.to_owned())?.set_unread_flag(unread).await?;
    Ok(())
}

pub async fn set_muted(core: &MatrixCore, room_id: &RoomId, muted: bool) -> Result<()> {
    use matrix_sdk::notification_settings::{IsEncrypted, IsOneToOne, RoomNotificationMode};

    let settings = core.client.notification_settings().await;
    let room = core.room(&room_id.to_owned())?;

    let result = if muted {
        settings.set_room_notification_mode(room_id, RoomNotificationMode::Mute).await
    } else {
        // Unmuting is `unmute_room`, not "delete the room's push rules".
        //
        // Deleting outright asks the server to remove whatever rules the SDK's
        // *cached* ruleset believes exist, and when that cache and the server
        // disagree the DELETE comes back 404 — at which point the SDK never
        // applies the change to its cache either, so the room stays muted
        // locally and every further click repeats the same doomed request.
        // That's the stream of `Push rule not found` in the log.
        //
        // `unmute_room` asks the question first: already unmuted, nothing to do;
        // muted by a rule, remove it; muted only because that's the default for
        // this kind of room, write an explicit "all messages" rule instead. It
        // also needs to know what kind of room this is to work out that default.
        let encrypted = if room.encryption_state().is_encrypted() {
            IsEncrypted::Yes
        } else {
            IsEncrypted::No
        };
        let one_to_one =
            if room.joined_members_count() == 2 { IsOneToOne::Yes } else { IsOneToOne::No };

        settings.unmute_room(room_id, encrypted, one_to_one).await
    };
    result.map_err(|e| Error::Other(e.to_string()))?;
    refresh_cached_mode(&settings, &room).await;
    Ok(())
}

/// Set how much a room notifies: everything, mentions only, or nothing.
///
/// "Nothing" is `set_muted`, so that turning it back off takes the careful
/// unmute path rather than a bare rule write.
pub async fn set_notify_mode(core: &MatrixCore, room_id: &RoomId, mode: NotifyMode) -> Result<()> {
    if mode == NotifyMode::Mute {
        return set_muted(core, room_id, true).await;
    }

    let settings = core.client.notification_settings().await;
    let room = core.room(&room_id.to_owned())?;
    settings
        .set_room_notification_mode(room_id, mode.into())
        .await
        .map_err(|e| Error::Other(e.to_string()))?;
    refresh_cached_mode(&settings, &room).await;
    Ok(())
}

async fn refresh_cached_mode(
    settings: &matrix_sdk::notification_settings::NotificationSettings,
    room: &Room,
) {
    let room_id = room.room_id();
    // `summarise` reads the mode from a per-room cache that the SDK only
    // refills when a sync brings the new `m.push_rules` back, so a summary
    // taken now would still report the old state. The rules read here are the
    // SDK's own, already updated by the call above, so this doesn't wait on the
    // server either.
    //
    // Not every unmute leaves a rule behind — dropping one that only duplicated
    // the default leaves no user-defined mode at all — and the "update" half of
    // the SDK's cache API can't express that, hence the clear.
    match settings.get_user_defined_room_notification_mode(room_id).await {
        Some(mode) => room.update_cached_user_defined_notification_mode(mode),
        None => room.clear_user_defined_notification_mode(),
    }
}

/// Mark a room read without opening it.
///
/// The timeline's own `mark_as_read` needs the room open, which "mark the
/// whole space read" can't ask for. A receipt on the latest event the room
/// list already knows about says the same thing, and clearing the manual
/// unread flag covers rooms marked unread by hand.
pub async fn mark_read(core: &MatrixCore, room_id: &RoomId) -> Result<()> {
    use matrix_sdk::ruma::{
        OwnedEventId,
        api::client::receipt::create_receipt::v3::ReceiptType,
        events::receipt::ReceiptThread,
    };
    use matrix_sdk_base::latest_event::LatestEventValue;

    let room = core.room(&room_id.to_owned())?;

    if let LatestEventValue::Remote(event) = room.latest_event() {
        let json: serde_json::Value = event.raw().deserialize_as_unchecked()?;
        if let Some(event_id) = json
            .get("event_id")
            .and_then(|id| id.as_str())
            .and_then(|id| OwnedEventId::try_from(id).ok())
        {
            room.send_single_receipt(ReceiptType::Read, ReceiptThread::Unthreaded, event_id)
                .await?;
        }
    }

    room.set_unread_flag(false).await?;
    Ok(())
}

pub async fn invite(core: &MatrixCore, room_id: &RoomId, user_id: &str) -> Result<()> {
    let user_id = matrix_sdk::ruma::UserId::parse(user_id)?;
    let room = core.room(&room_id.to_owned())?;

    // The server's answer to every one of these is the same 403, "Event is not
    // authorized", which tells nobody what to do about it. We have the state
    // to say which it is, so say it before asking.
    let us = core.own_user_id()?;
    let levels = room.power_levels_or_default().await;
    let name = room
        .cached_display_name()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "this room".to_owned());
    if let Some(problem) = invite_problem(
        levels.user_can_invite(&us),
        room.get_member(&user_id).await.ok().flatten().map(|m| m.membership().clone()),
        user_id.as_str(),
        &name,
    ) {
        return Err(Error::Other(problem));
    }

    room.invite_user_by_id(&user_id).await?;
    Ok(())
}

/// Why an invite can't work, from what we know before sending it.
fn invite_problem(
    can_invite: bool,
    their_membership: Option<MembershipState>,
    user_id: &str,
    room_name: &str,
) -> Option<String> {
    if !can_invite {
        return Some(format!(
            "you can't invite people to {room_name} — that takes more power than you have \
             there. ask one of its admins to invite them, or to raise yours"
        ));
    }
    match their_membership {
        Some(MembershipState::Ban) => Some(format!(
            "{user_id} is banned from {room_name}, so they can't be invited until someone \
             unbans them"
        )),
        Some(MembershipState::Join) => Some(format!("{user_id} is already in {room_name}")),
        Some(MembershipState::Invite) => Some(format!("{user_id} already has an invite")),
        _ => None,
    }
}

#[cfg(test)]
mod room_type_tests {
    use super::*;
    use matrix_sdk::ruma::room::RoomType;

    use crate::matrix::packs::PACK_ROOM_TYPE;

    #[test]
    fn an_ordinary_room_is_neither() {
        assert!(!is_utility_room_type(None));
        assert!(!is_call_room_type(None));
    }

    #[test]
    fn our_pack_rooms_stay_out_of_the_sidebar() {
        assert!(is_utility_room_type(Some(PACK_ROOM_TYPE)));
    }

    #[test]
    fn a_voice_room_belongs_in_the_sidebar() {
        // The bug this guards: every one of these spellings used to be read as
        // "some room type we don't know", which hid the room entirely.
        for room_type in ["m.video_room", "io.element.video", "org.matrix.msc3417.call"] {
            assert!(is_call_room_type(Some(room_type)), "{room_type} should be a call room");
            assert!(!is_utility_room_type(Some(room_type)), "{room_type} should be visible");
        }
    }

    #[test]
    fn only_a_message_still_encrypted_is_one() {
        let event = |kind: &str, content: serde_json::Value| {
            serde_json::json!({ "type": kind, "sender": "@a:x", "origin_server_ts": 5, "content": content })
        };
        let sealed = serde_json::json!({ "algorithm": "m.megolm.v1.aes-sha2" });
        assert_eq!(encrypted_message(&event("m.room.encrypted", sealed.clone())), Some(("@a:x".to_owned(), 5)));
        assert_eq!(encrypted_message(&event("m.room.message", sealed)), None);
        assert_eq!(encrypted_message(&event("m.room.encrypted", serde_json::json!({}))), None, "deleted");
        for (relation, counts) in [("m.replace", false), ("m.annotation", false), ("m.thread", true)] {
            let content = serde_json::json!({ "algorithm": "m.megolm.v1.aes-sha2", "m.relates_to": { "rel_type": relation } });
            assert_eq!(encrypted_message(&event("m.room.encrypted", content)).is_some(), counts, "{relation}");
        }
    }

    #[test]
    fn space_children_follow_the_spec_order() {
        let child = |order: Option<&str>, ts: u64, id: &str| ChildOrder {
            order: order.map(str::to_owned),
            ts,
            id: id.to_owned(),
        };
        let mut children = [
            child(None, 1, "!late-unordered"),
            child(Some("b"), 9, "!b"),
            child(None, 1, "!early-unordered"),
            child(Some("a"), 50, "!a"),
        ];
        children.sort_by(ChildOrder::cmp);
        let ids: Vec<_> = children.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["!a", "!b", "!early-unordered", "!late-unordered"]);
    }

    #[test]
    fn a_call_ring_previews_as_words() {
        let ring = serde_json::json!({
            "type": "org.matrix.msc4075.rtc.notification",
            "content": { "notification_type": "ring" },
        });
        assert_eq!(preview_from_content(&ring).as_deref(), Some("started a call"));
    }

    #[test]
    fn a_reply_preview_drops_the_fallback_quote() {
        let reply = |body: &str| {
            serde_json::json!({
                "type": "m.room.message",
                "content": {
                    "msgtype": "m.text",
                    "body": body,
                    "m.relates_to": {
                        "m.in_reply_to": { "event_id": "$orig" },
                    },
                },
            })
        };
        assert_eq!(
            preview_from_content(&reply("> <@dripauskaite:m.uwu.lt> sitas tada\n\njo, gerai")).as_deref(),
            Some("jo, gerai"),
        );
        assert_eq!(
            preview_from_content(&reply("> <@a:x> line 1\n>\n> line 3\n\nactual reply")).as_deref(),
            Some("actual reply"),
        );
        assert_eq!(
            preview_from_content(&reply("> <@a:x> crlf\r\n\r\nhello")).as_deref(),
            Some("hello"),
        );
        assert_eq!(
            preview_from_content(&reply("reply without fallback")).as_deref(),
            Some("reply without fallback"),
        );
        assert_eq!(
            preview_from_content(&reply(">:( angry face")).as_deref(),
            Some(">:( angry face"),
        );

        // A plain blockquote in a non-reply message is kept intact.
        let quote = serde_json::json!({
            "type": "m.room.message",
            "content": {
                "msgtype": "m.text",
                "body": "> quoted line\n\ncomment",
            },
        });
        assert_eq!(preview_from_content(&quote).as_deref(), Some("> quoted line\n\ncomment"));

        // An edit event prefers `m.new_content.body` over the `* ` fallback.
        let edit = serde_json::json!({
            "type": "m.room.message",
            "content": {
                "msgtype": "m.text",
                "body": "* fixed typo",
                "m.new_content": {
                    "msgtype": "m.text",
                    "body": "fixed typo",
                },
                "m.relates_to": {
                    "rel_type": "m.replace",
                    "event_id": "$orig",
                },
            },
        });
        assert_eq!(preview_from_content(&edit).as_deref(), Some("fixed typo"));
    }

    #[test]
    fn an_invite_says_why_it_cant_work() {
        let problem = |can, m| invite_problem(can, m, "@faux:m.uwu.lt", "UwU");

        assert!(problem(false, None).unwrap().contains("more power"));
        assert!(problem(true, Some(MembershipState::Ban)).unwrap().contains("banned"));
        assert!(problem(true, Some(MembershipState::Join)).unwrap().contains("already in"));
        // Someone who left, or was never here, is exactly who invites are for.
        assert_eq!(problem(true, Some(MembershipState::Leave)), None);
        assert_eq!(problem(true, None), None);
    }

    #[test]
    fn a_private_room_in_a_space_lets_its_members_in() {
        let space = matrix_sdk::ruma::owned_room_id!("!space:veil.gg");
        assert_eq!(
            serde_json::to_value(space_members_only(space)).unwrap(),
            serde_json::json!({
                "join_rule": "restricted",
                "allow": [{ "type": "m.room_membership", "room_id": "!space:veil.gg" }],
            }),
        );
    }

    #[test]
    fn a_voice_room_we_make_is_one_we_recognise() {
        assert!(is_call_room_type(Some(VOICE_ROOM_TYPE)));
        assert_eq!(VOICE_ROOM_TYPE, RoomType::Call.as_str());
    }

    #[test]
    fn everyone_can_join_a_call_in_a_room_we_make() {
        let levels = power_levels_for_calls();
        assert_eq!(levels["events"]["org.matrix.msc3401.call.member"], 0);
        // Restated, not dropped: the override replaces the whole map.
        assert_eq!(levels["events"]["m.room.power_levels"], 100);
    }

    #[test]
    fn a_room_type_we_dont_know_is_still_shown() {
        assert!(!is_utility_room_type(Some("com.example.something")));
        assert!(!is_call_room_type(Some("com.example.something")));
    }

    #[test]
    fn taken_aliases_get_a_number() {
        assert_eq!(alias_candidates("meow").take(3).collect::<Vec<_>>(), ["meow", "meow-2", "meow-3"]);
    }

    #[test]
    fn a_space_is_not_utility() {
        // Spaces have their own flag and their own rail; classifying them as
        // storage here would take them out of both.
        assert!(!is_utility_room_type(Some("m.space")));
    }

    #[test]
    fn parses_invite_links_and_addresses() {
        assert_eq!(
            parse_join_target("https://m.uwu.lt/#/!tHiLP8bmfunepCDWy17dZ13wLUCLONkyQB6zvHBwsY4"),
            Some(("!tHiLP8bmfunepCDWy17dZ13wLUCLONkyQB6zvHBwsY4".into(), vec!["m.uwu.lt".into()]))
        );
        assert_eq!(
            parse_join_target("https://matrix.to/#/%23uwu%3Am.uwu.lt?via=m.uwu.lt"),
            Some(("#uwu:m.uwu.lt".into(), vec!["m.uwu.lt".into()]))
        );
        assert_eq!(
            parse_join_target("horo://join/!abc:m.uwu.lt?via=m.uwu.lt"),
            Some(("!abc:m.uwu.lt".into(), vec!["m.uwu.lt".into()]))
        );
        assert_eq!(
            parse_join_target("matrix:r/uwu:m.uwu.lt"),
            Some(("#uwu:m.uwu.lt".into(), vec![]))
        );
        assert_eq!(
            parse_join_target("matrix:roomid/abc:m.uwu.lt?via=m.uwu.lt"),
            Some(("!abc:m.uwu.lt".into(), vec!["m.uwu.lt".into()]))
        );
        assert_eq!(
            parse_join_target("#uwu:m.uwu.lt"),
            Some(("#uwu:m.uwu.lt".into(), vec![]))
        );
        assert_eq!(
            parse_join_target("https://uwu.lt/join/#uwu:m.uwu.lt"),
            Some(("#uwu:m.uwu.lt".into(), vec![]))
        );
        assert_eq!(
            first_invite_link("come join us at horo://join/#uwu:m.uwu.lt!"),
            Some("horo://join/#uwu:m.uwu.lt".into())
        );
        assert_eq!(
            first_invite_link("https://matrix.to/#/#uwu:m.uwu.lt"),
            Some("https://matrix.to/#/#uwu:m.uwu.lt".into())
        );
        assert_eq!(first_invite_link("check https://example.com/hello"), None);
        assert_eq!(first_invite_link("just talking about #uwu:m.uwu.lt"), None);
    }
}
